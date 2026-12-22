//! `fjo branch`, whole command lines against a fake server.

use std::sync::Arc;

use forgejo_core::http::FakeTransport;
use forgejo_core::http::transport::Canned;
use serde_json::json;

use crate::cmd::support::testing as t;

const SHA: &str = "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed";

fn branch(name: &str, protected: bool) -> String {
    format!(
        r#"{{"name":"{name}","protected":{protected},"effective_branch_protection_name":"{}","required_approvals":{},"status_check_contexts":[],"user_can_push":true,"user_can_merge":true,"commit":{{"id":"{SHA}","message":"Add the thing\n\nbody","author":{{"name":"Alice"}}}}}}"#,
        if protected { name } else { "" },
        u8::from(protected)
    )
}

/// A server whose `o/r` has `main` (default, protected by its own rule), `feature`, and
/// `release/1` (protected only by `release/*`).
fn server() -> FakeTransport {
    server_from(t::transport())
}

/// [`server`], on top of `fake`: a route `fake` already answers wins, so a test overrides one by
/// registering it first.
fn server_from(fake: FakeTransport) -> FakeTransport {
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/git/commits/v1.2",
        Canned::json(200, r#"{"sha":"f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed"}"#),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r",
        Canned::json(200, r#"{"full_name":"o/r","default_branch":"main"}"#),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/empty",
        Canned::json(200, r#"{"full_name":"o/empty","default_branch":"main"}"#),
    );
    let fake = t::on_fn(fake, "GET", "/api/v1/repos/o/r/branches", |c| {
        t::paged(c, &format!("[{},{}]", branch("main", true), branch("feature", false)))
    });
    let fake = t::on_fn(fake, "GET", "/api/v1/repos/o/empty/branches", |c| t::paged(c, "[]"));
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/branches/main",
        Canned::json(200, branch("main", true)),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/branches/feature",
        Canned::json(200, branch("feature", false)),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/branches/release%2F1",
        Canned::json(
            200,
            branch("release/1", true).replace(
                r#""effective_branch_protection_name":"release/1""#,
                r#""effective_branch_protection_name":"release/*""#,
            ),
        ),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/branches/nope",
        Canned::json(404, r#"{"message":"branch does not exist"}"#),
    );
    let fake = t::on(
        fake,
        "POST",
        "/api/v1/repos/o/r/branches",
        Canned::json(201, branch("topic", false)),
    );
    let fake = t::on(fake, "PATCH", "/api/v1/repos/o/r/branches/feature", t::empty());
    t::on(fake, "DELETE", "/api/v1/repos/o/r/branches/feature", t::empty())
}

fn fake() -> Arc<FakeTransport> {
    Arc::new(server())
}

fn writes(fake: &FakeTransport) -> Vec<String> {
    t::requests(fake).into_iter().filter(|r| !r.starts_with("GET ")).collect()
}

fn run(argv: &[&str]) -> (forgejo_core::Result<()>, String, Arc<FakeTransport>) {
    let fake = fake();
    let (result, out) = t::run_captured(argv, fake.clone(), t::checkout);
    (result, out, fake)
}

#[test]
fn list_marks_default_and_protected() {
    let (result, out, _) = run(&["branch", "list"]);
    result.unwrap();
    assert!(
        out.lines().any(|l| l.starts_with("main\t") && l.ends_with("default, protected")),
        "{out}"
    );
    assert!(out.lines().any(|l| l.starts_with("feature\t") && l.ends_with('\t')), "{out}");
}

#[test]
fn list_json_skips_the_repo_lookup() {
    let (result, _, fake) = run(&["branch", "list", "--json", "name"]);
    result.unwrap();
    assert!(t::calls(&fake, "GET", "/api/v1/repos/o/r").is_empty(), "{:?}", t::requests(&fake));
}

/// Bug this prevents: `-S` sent as a filter Forgejo's route does not have, so that every branch is
/// listed, or applied to the first page alone.
#[test]
fn list_search_filters_every_page_here() {
    let fake = Arc::new(t::on_fn(server(), "GET", "/api/v1/repos/o/many/branches", |c| {
        let page: usize = c.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
        let names = [["rel-1", "main"], ["Rel-2", "x"], ["y", "rel-3"]];
        let page = names.get(page - 1).map(|names| names.map(|n| branch(n, false)).join(","));
        Canned::json(200, format!("[{}]", page.unwrap_or_default()))
            .with_header("x-total-count", "6")
    }));
    let list = |argv: &[&str]| {
        let argv = [&["branch", "list", "-R", "o/many", "--jq", ".[].name"], argv].concat();
        let (result, out) = t::run_captured(&argv, fake.clone(), t::checkout);
        result.unwrap();
        out
    };
    assert_eq!(list(&["-S", "rel"]), "rel-1\nRel-2\nrel-3\n");
    assert_eq!(list(&["-S", "rel", "-L", "1", "--page", "2"]), "Rel-2\n");
}

#[test]
fn view_defaults_to_the_current_branch() {
    let (result, out, fake) = run(&["branch", "view"]);
    result.unwrap();
    assert_eq!(t::requests(&fake), ["GET /api/v1/repos/o/r/branches/feature"]);
    assert!(out.contains("you can push\tyes"), "{out}");
}

#[test]
fn create_sends_the_commit_a_source_names() {
    let (result, _, fake) = run(&["branch", "create", "topic"]);
    result.unwrap();
    let body = t::body(&fake, "POST", "/api/v1/repos/o/r/branches");
    assert_eq!(body, json!({"new_branch_name": "topic"}));

    let (result, _, fake) = run(&["branch", "create", "topic", "-s", "v1.2"]);
    result.unwrap();
    let body = t::body(&fake, "POST", "/api/v1/repos/o/r/branches");
    assert_eq!(body, json!({"new_branch_name": "topic", "old_ref_name": SHA}));
}

#[test]
fn create_refuses_a_name_git_would_refuse_before_any_request() {
    let argv: Vec<std::ffi::OsString> =
        ["fjo", "branch", "create", "a..b"].iter().map(Into::into).collect();
    assert!(crate::cli::Parsed::from_argv(&argv).is_err(), "a..b is not a branch name");
}

#[test]
fn delete_refuses_the_default_branch_before_any_delete() {
    let (result, _, fake) = run(&["branch", "delete", "main", "--yes"]);
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 2);
    assert!(err.to_string().contains("default branch"), "{err}");
    assert!(writes(&fake).is_empty(), "{:?}", writes(&fake));
}

#[test]
fn delete_three_with_one_missing_deletes_nothing_and_exits_as_the_miss() {
    let (result, _, fake) = run(&["branch", "delete", "feature", "nope", "release/1", "--yes"]);
    let err = result.unwrap_err();
    // The failures share one code (a missing branch, 5), so the command exits with it.
    assert_eq!(err.exit_code(), 5);
    assert!(matches!(err.kind(), forgejo_core::ErrorKind::TargetsFailed { .. }), "{err:?}");
    assert!(writes(&fake).is_empty(), "{:?}", writes(&fake));
}

#[test]
fn delete_needs_yes_without_a_terminal() {
    let (result, _, fake) = run(&["branch", "delete", "feature"]);
    let err = result.unwrap_err();
    assert!(err.to_string().contains("--yes"), "{err}");
    assert!(writes(&fake).is_empty());
}

#[test]
fn rename_patches_the_branch_with_its_new_name() {
    let (result, _, fake) = run(&["branch", "rename", "feature", "feature-2"]);
    result.unwrap();
    assert_eq!(
        t::body(&fake, "PATCH", "/api/v1/repos/o/r/branches/feature"),
        json!({"name": "feature-2"})
    );
}

/// A `--source` nothing has is the ref that is missing, not the branch being made; it is looked
/// up first, because the server answers the create with a 500.
#[test]
fn create_from_a_missing_source_names_the_source() {
    let fake = Arc::new(server_from(t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/git/commits/nope",
        Canned::json(404, r#"{"message":"object does not exist"}"#),
    )));
    let (result, _) =
        t::run_captured(&["branch", "create", "topic", "-s", "nope"], fake.clone(), t::checkout);
    assert!(t::calls(&fake, "POST", "/api/v1/repos/o/r/branches").is_empty());
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 5);
    assert!(err.to_string().contains("ref nope"), "{err}");
}

/// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty list, per leaf.
#[test]
fn every_leaf_in_every_output_mode() {
    let fake = fake();
    let runs: &[&[&str]] = &[
        &["branch", "list"],
        &["branch", "list", "--json", "name,protected"],
        &["branch", "list", "--jq", ".[].name"],
        &["branch", "list", "--json"],
        &["branch", "list", "-R", "o/empty"],
        &["branch", "list", "-R", "o/empty", "--json", "name"],
        &["branch", "view", "main"],
        &["branch", "view", "main", "--json", "name,user_can_push"],
        &["branch", "view", "--json"],
        &["branch", "create", "topic"],
        &["branch", "create", "topic", "--jq", ".name"],
        &["branch", "rename", "feature", "feature-2"],
        &["branch", "delete", "feature", "--yes"],
    ];
    insta::assert_snapshot!(t::output_report(runs, &fake, t::checkout));
}

/// Bug this prevents: `fjo branch delete` failing for a branch that was deleted meanwhile, because
/// Forgejo answers 500, not 404, for a branch it does not have.
#[test]
fn a_branch_deleted_meanwhile_is_done_and_a_server_error_is_not() {
    let asked = std::sync::atomic::AtomicUsize::new(0);
    let fake = t::on_fn(server(), "GET", "/api/v1/repos/o/r/branches/racy", move |_| {
        match asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed) {
            0 => Canned::json(200, branch("racy", false)),
            _ => Canned::json(404, r#"{"message":"The target couldn't be found."}"#),
        }
    });
    let broken = || Canned::json(500, r#"{"message":"DeleteBranch"}"#);
    let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/branches/racy", broken());
    let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/branches/release%2F1", broken());
    let fake = Arc::new(fake);
    let delete =
        |b: &str| t::run_captured(&["branch", "delete", b, "--yes"], fake.clone(), t::checkout).0;
    delete("racy").unwrap();
    assert_eq!(delete("release/1").unwrap_err().exit_code(), 7);
}

/// Bug this prevents: "protected -" for a protected branch, whose rule Forgejo names to
/// administrators alone.
#[test]
fn a_protected_branch_whose_rule_is_not_told_says_yes() {
    let untold =
        branch("main", true).replace(r#""effective_branch_protection_name":"main""#, r#""x":0"#);
    let fake =
        t::on(t::transport(), "GET", "/api/v1/repos/o/r/branches/main", Canned::json(200, untold));
    let (result, out) = t::run_captured(&["branch", "view", "main"], Arc::new(fake), t::checkout);
    result.unwrap();
    assert!(out.contains("protected\tyes\n"), "{out}");
}

/// Bug this prevents: "already exists: `fjo branch view topic`" for a name a tag has, where there
/// is no branch to view.
#[test]
fn a_conflict_points_at_the_branch_only_when_there_is_one() {
    let taken = |message: &str| Canned::json(409, format!(r#"{{"message":"{message}"}}"#));
    let create = |name: &str, message: &str| {
        let fake = t::on(t::transport(), "POST", "/api/v1/repos/o/r/branches", taken(message));
        let fake = Arc::new(server_from(fake));
        let err = t::run_captured(&["branch", "create", name], fake, t::checkout).0.unwrap_err();
        let color = forgejo_core::error::render::Color::Never;
        forgejo_core::error::render::render(&err, color)
    };
    let branch = create("feature", "The branch already exists.");
    assert!(branch.contains("fjo branch view feature --host forge.test -R o/r"), "{branch}");
    let tag = create("nope", "The branch with the same tag already exists.");
    assert!(tag.contains("same tag") && !tag.contains("branch view"), "{tag}");
}

/// The rename is offered here only in a checkout of the repository that has the branch, with the
/// remote that is the repository's, whatever else `origin` is.
#[test]
fn the_local_rename_names_the_remote_that_is_the_repository() {
    use forgejo_core::context::git::FakeGit;
    let args =
        super::write::RenameArgs { from: "feature".parse().unwrap(), to: "it's".parse().unwrap() };
    let fork = || {
        FakeGit::repo()
            .with_remote("origin", "https://git.example.org/me/r.git")
            .with_remote("upstream", "https://git.example.org/o/r.git")
    };
    let here = |git: FakeGit| super::write::rename_here(&git, &t::here("o", "r"), &args);
    assert_eq!(
        here(fork().with_rev("refs/heads/feature")).as_deref(),
        Some(
            r"git branch -m feature 'it'\''s' && git fetch --prune upstream && git branch -u 'upstream/it'\''s' 'it'\''s'"
        )
    );
    assert_eq!(here(fork()), None, "a checkout without the branch");
    let other = FakeGit::repo().with_remote("origin", "https://git.example.org/me/r.git");
    assert_eq!(here(other.with_rev("refs/heads/feature")), None, "another repository's");
}
