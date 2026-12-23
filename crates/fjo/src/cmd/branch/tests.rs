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

/// The branch `name`, to which the server applies `rule`: none when it is empty.
fn ruled_by(name: &str, rule: &str) -> String {
    let own = format!(r#""effective_branch_protection_name":"{name}""#);
    let rule = rule.replace('\\', r"\\");
    branch(name, true)
        .replace(&own, &format!(r#""effective_branch_protection_name":"{rule}""#))
        .replace(r#""protected":true"#, &format!(r#""protected":{}"#, !rule.is_empty()))
}

const MAIN_RULE: &str = r#"{"rule_name":"main","required_approvals":1,"enable_push":false,"enable_status_check":true,"status_check_contexts":["ci/build"],"push_whitelist_usernames":[],"push_whitelist_teams":[]}"#;
const RELEASE_RULE: &str = r#"{"rule_name":"release/*","required_approvals":2,"enable_push":true,"enable_push_whitelist":true,"push_whitelist_usernames":["alice"],"push_whitelist_teams":["ops"],"status_check_contexts":[]}"#;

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
    let gone = || Canned::json(404, r#"{"message":"The target couldn't be found."}"#);
    let fake = t::on(fake, "GET", "/api/v1/repos/o/r/tags/v1.2", {
        Canned::json(200, format!(r#"{{"name":"v1.2","commit":{{"sha":"{SHA}"}}}}"#))
    });
    let fake = t::on(fake, "GET", "/api/v1/repos/o/r/branches/v1.2", gone());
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
    // The rule made last, which its branch has from then on.
    let made = Arc::new(std::sync::Mutex::new(String::new()));
    let fake = [("feature", "feature", ""), ("release/1", "release%2F1", "release/*")]
        .into_iter()
        .fold(fake, |fake, (name, path, covered)| {
            let made = made.clone();
            t::on_fn(fake, "GET", &format!("/api/v1/repos/o/r/branches/{path}"), move |_| {
                let made = made.lock().unwrap();
                let rule = if *made == name { name } else { covered };
                Canned::json(200, ruled_by(name, rule))
            })
        });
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
    let fake = t::on_fn(fake, "GET", "/api/v1/repos/o/r/pulls", |c| t::paged(c, "[]"));
    let fake = t::on(fake, "PATCH", "/api/v1/repos/o/r/branches/feature", t::empty());
    let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/branches/feature", t::empty());
    let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/branch_protections/main", t::empty());
    let fake = t::on_fn(fake, "POST", "/api/v1/repos/o/r/branch_protections", move |c| {
        let body: serde_json::Value = serde_json::from_str(&c.body_str()).unwrap();
        *made.lock().unwrap() = body["rule_name"].as_str().unwrap().to_owned();
        Canned::json(201, c.body_str())
    });
    let fake = patching(fake, "main", MAIN_RULE);
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/branch_protections",
        Canned::json(200, format!("[{MAIN_RULE},{RELEASE_RULE}]")),
    );
    t::on(fake, "GET", "/api/v1/user", Canned::json(200, r#"{"id":1,"login":"tester"}"#))
}

/// `fake`, which edits the rule at `path`, `rule`, as Forgejo does: what is sent, on top of it.
fn patching(fake: FakeTransport, path: &str, rule: &str) -> FakeTransport {
    let rule: serde_json::Value = serde_json::from_str(rule).unwrap();
    t::on_fn(fake, "PATCH", &format!("/api/v1/repos/o/r/branch_protections/{path}"), move |c| {
        let mut rule = rule.clone();
        let sent: serde_json::Value = serde_json::from_str(&c.body_str()).unwrap();
        rule.as_object_mut().unwrap().extend(sent.as_object().unwrap().clone());
        Canned::json(200, rule.to_string())
    })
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
fn delete_two_with_one_missing_deletes_nothing_and_exits_as_the_miss() {
    let (result, _, fake) = run(&["branch", "delete", "feature", "nope", "--yes"]);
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

/// Bug this prevents: pull requests closed by a deletion nobody asked to close them. `--yes`, which
/// a script gives for the deletion, is not asking for that.
#[test]
fn delete_leaves_a_branch_that_pull_requests_need_unless_told_to_close_them() {
    let pull = |number: u8, head: &str, repo: u8, base: &str| {
        format!(
            r#"{{"number":{number},"head":{{"ref":"{head}","repo_id":{repo}}},"base":{{"ref":"{base}","repo_id":1}}}}"#
        )
    };
    let pulls = [
        pull(5, "feature", 1, "main"),
        pull(6, "x", 1, "feature"),
        // A fork's own branch of that name.
        pull(7, "feature", 2, "main"),
        pull(8, "other", 1, "main"),
    ];
    let open = format!("[{}]", pulls.join(","));
    let fake = t::on_fn(t::transport(), "GET", "/api/v1/repos/o/r/pulls", move |c| {
        assert!(c.query.contains("state=open"), "{}", c.query);
        t::paged(c, &open)
    });
    let fake = Arc::new(server_from(fake));
    let run = |more: &[&str]| {
        let argv = [&["branch", "delete", "feature"], more].concat();
        t::run_both(&argv, &fake, t::checkout)
    };
    let e = run(&["--yes"]).result.unwrap_err();
    assert_eq!(e.exit_code(), 2);
    let said = e.to_string();
    assert!(said.contains("the open pull requests #5 (from it), #6 (into it)"), "{said}");
    assert!(!said.contains("#7") && !said.contains("#8"), "{said}");
    let hint = e.ctx.hint.clone().unwrap_or_default();
    assert!(hint.contains("pr edit 6") && hint.contains("--base main"), "{hint}");
    // Told to, it still asks, and names them.
    let said = run(&["--close-prs"]).result.unwrap_err().to_string();
    assert!(said.contains("which closes the open pull requests #5 (from it), #6"), "{said}");
    assert!(writes(&fake).is_empty());
    let done = run(&["--close-prs", "--yes"]);
    done.result.unwrap();
    assert!(done.err.contains("closes the open pull requests #5"), "{}", done.err);
    assert_eq!(writes(&fake).len(), 1);
}

/// Bug this prevents: pull requests closed that nobody was told of, because the list of them could
/// not be read. One that the caller may not see at all is no reason to keep the branch for good.
#[test]
fn delete_leaves_a_branch_when_it_cannot_tell_what_that_closes() {
    let run_with = |pulls: bool, broken: &str, status: u16, more: &[&str]| {
        let fork = format!(
            r#"{{"full_name":"o/r","default_branch":"main","fork":true,"forks_count":1,
            "has_pull_requests":{pulls},"parent":{{"full_name":"up/r"}}}}"#
        );
        let answer = Canned::json(status, r#"{"message":"no"}"#);
        let fake = t::on(t::transport(), "GET", broken, answer);
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r", Canned::json(200, fork));
        let forks = t::one_page(r#"[{"full_name":"al/r"}]"#);
        let mut fake = t::on(fake, "GET", "/api/v1/repos/o/r/forks", forks);
        for repo in ["o/r", "up/r", "al/r"] {
            fake = t::on(fake, "GET", &format!("/api/v1/repos/{repo}/pulls"), t::one_page("[]"));
        }
        let fake = Arc::new(server_from(fake));
        let argv = [&["branch", "delete", "feature", "--yes"], more].concat();
        let ran = t::run_both(&argv, &fake, t::checkout);
        (ran.result, ran.err, writes(&fake).len())
    };
    let run = |broken: &str, status: u16, more: &[&str]| run_with(true, broken, status, more);
    let [here, up, fork] = ["o/r", "up/r", "al/r"].map(|r| format!("/api/v1/repos/{r}/pulls"));
    for broken in [here.as_str(), &up, &fork, "/api/v1/repos/o/r/forks"] {
        for status in [500, 502] {
            let (result, _, deleted) = run(broken, status, &[]);
            let e = result.unwrap_err();
            let hint = e.ctx.hint.clone().unwrap_or_default();
            assert!(deleted == 0 && hint.contains("--close-prs deletes it all the same"), "{e:?}");
            let (result, said, deleted) = run(broken, status, &["--close-prs"]);
            result.unwrap();
            assert!(deleted == 1 && said.contains("could not look for"), "{said}");
        }
    }
    // Its own list is always asked for: whoever may see the code alone is told that it is not there.
    for status in [403, 404] {
        let (result, _, deleted) = run(&here, status, &[]);
        let e = result.unwrap_err();
        let said = format!("{e} {:?}", e.ctx.hint);
        assert!(deleted == 0 && said.contains("--close-prs deletes it all the same"), "{said}");
        let (result, _, deleted) = run(&here, status, &["--close-prs"]);
        result.unwrap();
        assert_eq!(deleted, 1);
    }
    let (result, _, deleted) = run_with(false, &here, 404, &[]);
    result.unwrap();
    assert_eq!(deleted, 1, "its pull requests are off");
    for (closed, what) in [(&up, "the repository this one was forked from"), (&fork, "1 fork")] {
        for status in [403, 404] {
            let (result, said, deleted) = run(closed, status, &[]);
            result.unwrap();
            assert!(deleted == 1 && said.contains(&format!("in {what};")), "{said}");
        }
    }
}

/// Bug this prevents: an open pull request that was found not named, because another list could not
/// be read, and then closed by the --close-prs that the error advised.
#[test]
fn delete_names_what_it_found_though_another_list_fails() {
    let repo = r#"{"full_name":"o/r","default_branch":"main","fork":true,"forks_count":1,
        "parent":{"full_name":"up/r"}}"#;
    let from = r#"[{"number":9,"head":{"ref":"feature","repo":{"full_name":"o/r"}},
        "base":{"ref":"main"}}]"#;
    let mut fake = t::on(t::transport(), "GET", "/api/v1/repos/o/r", Canned::json(200, repo));
    for (path, answer) in [
        ("o/r/pulls", t::one_page("[]")),
        ("o/r/forks", t::one_page(r#"[{"full_name":"al/r"}]"#)),
        ("up/r/pulls", t::one_page(from)),
        ("al/r/pulls", Canned::json(502, "{}")),
    ] {
        fake = t::on(fake, "GET", &format!("/api/v1/repos/{path}"), answer);
    }
    let fake = Arc::new(server_from(fake));
    let run = |more: &[&str]| {
        let argv = [&["branch", "delete", "feature", "--yes"], more].concat();
        t::run_both(&argv, &fake, t::checkout)
    };
    let refused = run(&[]).result.unwrap_err().to_string();
    assert!(refused.contains("would close the open pull requests up/r#9"), "{refused}");
    assert!(writes(&fake).is_empty());
    let done = run(&["--close-prs"]);
    done.result.unwrap();
    assert!(done.err.contains("closes the open pull requests up/r#9"), "{}", done.err);
    assert!(done.err.contains("may be more open pull requests from feature"), "{}", done.err);
    assert!(done.err.contains("the pull requests of al/r could not be read"), "{}", done.err);
    assert_eq!(writes(&fake).len(), 1);
}

/// Bug this prevents: the pull request a fork's branch was made for, in the repository it was forked
/// from, closed without a word. Also where the fork is given by a name it had before.
#[test]
fn delete_looks_for_pull_requests_where_the_repository_was_forked_from() {
    let of = |id: u32, repo: &str| {
        format!(
            r#"{{"number":9,"head":{{"ref":"feature","repo":{{"id":{id},"full_name":"{repo}"}}}},"base":{{"ref":"main"}}}}"#
        )
    };
    for (id, repo, kept) in
        [(0, "o/r", true), (0, "someone/r", false), (4, "o/new", true), (5, "o/r", false)]
    {
        let fork = r#"{"id":4,"full_name":"o/new","default_branch":"main","fork":true,"parent":{"full_name":"up/r"}}"#;
        let fake = t::on(t::transport(), "GET", "/api/v1/repos/o/r", Canned::json(200, fork));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls", t::one_page("[]"));
        let there = t::one_page(&format!("[{}]", of(id, repo)));
        let fake = Arc::new(server_from(t::on(fake, "GET", "/api/v1/repos/up/r/pulls", there)));
        let argv = ["branch", "delete", "feature", "--yes"];
        let result = t::run_captured(&argv, fake.clone(), t::checkout).0;
        assert_eq!(result.is_err(), kept, "{result:?}");
        if let Err(e) = result {
            assert!(e.to_string().contains("up/r#9 (from it)"), "{e}");
        }
        assert_eq!(writes(&fake).is_empty(), kept);
    }
}

#[test]
fn a_renamed_default_branch_is_said_to_be_the_default() {
    let says = |from: &str| {
        crate::runtime::testing::draw_for(crate::output::Term { tty: true, ..t::term() });
        let patched = t::on(t::transport(), "PATCH", "/api/v1/repos/o/r/branches/main", t::empty());
        let argv = ["branch", "rename", from, "trunk"];
        let (result, said) = t::run_said(&argv, Arc::new(server_from(patched)), t::checkout);
        result.unwrap();
        said
    };
    let said = says("main");
    assert!(said.contains("trunk is now the default branch of o/r"), "{said}");
    let said = says("feature");
    assert!(said.contains("Renamed branch feature") && !said.contains("default"), "{said}");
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

/// Bug this prevents: a branch made from the tag `both` when the branch `both` was meant, because
/// Forgejo looks a name up as a tag first.
#[test]
fn create_from_a_name_a_branch_and_a_tag_have_is_refused() {
    let other = "0123456789abcdef0123456789abcdef01234567";
    let commit = || Canned::json(200, format!(r#"{{"sha":"{SHA}"}}"#));
    let server = |tip: &str| {
        let at = "/api/v1/repos/o/r";
        let fake = t::on(server(), "GET", &format!("{at}/git/commits/both"), commit());
        let fake = t::on(fake, "GET", &format!("{at}/git/commits/heads%2Fboth"), commit());
        let tag = format!(r#"{{"name":"both","commit":{{"sha":"{SHA}"}}}}"#);
        let fake = t::on(fake, "GET", &format!("{at}/tags/both"), Canned::json(200, tag));
        let tip = format!(r#"{{"name":"both","commit":{{"id":"{tip}"}}}}"#);
        Arc::new(t::on(fake, "GET", &format!("{at}/branches/both"), Canned::json(200, tip)))
    };
    let create = |source: &str, fake: &Arc<FakeTransport>| {
        t::run_captured(&["branch", "create", "topic", "-s", source], fake.clone(), t::checkout).0
    };
    // Nothing is really called `heads/both` or `tags/both`.
    let server = |tip: &str| {
        let gone = || Canned::json(404, r#"{"message":"The target couldn't be found."}"#);
        ["branches", "tags"].into_iter().fold(server(tip), |fake, kind| {
            Arc::new(t::on(
                Arc::into_inner(fake).unwrap(),
                "GET",
                &format!("/api/v1/repos/o/r/{kind}/heads%2Fboth"),
                gone(),
            ))
        })
    };
    let fake = server(other);
    let err = create("both", &fake).unwrap_err();
    assert_eq!(err.exit_code(), 2);
    for says in ["heads/both", "tags/both", "f36d1a7", "0123456"] {
        assert!(err.to_string().contains(says), "{err}");
    }
    assert!(writes(&fake).is_empty(), "{:?}", writes(&fake));
    create("heads/both", &fake).unwrap();
    // One commit, so nothing hangs on which it is.
    create("both", &server(SHA)).unwrap();
}

/// Bug this prevents: a script that goes through the branches, one of which is really called
/// `heads/feature`, and has something made from `feature` instead.
#[test]
fn create_from_a_branch_whose_name_starts_with_heads_is_refused_unless_it_is_that_commit() {
    let other = "0123456789abcdef0123456789abcdef01234567";
    let gone = || Canned::json(404, r#"{"message":"The target couldn't be found."}"#);
    let at = "/api/v1/repos/o/r";
    for (kind, dir) in [("branch", "heads"), ("tag", "tags")] {
        for (literal, refused) in [(other, true), (SHA, false)] {
            let found = |what: &str| {
                let has = what == kind;
                let id = if what == "tag" { "sha" } else { "id" };
                let body = format!(r#"{{"name":"heads/feature","commit":{{"{id}":"{literal}"}}}}"#);
                if has { Canned::json(200, body) } else { gone() }
            };
            let commit = Canned::json(200, format!(r#"{{"sha":"{SHA}"}}"#));
            let fake = t::on(server(), "GET", &format!("{at}/git/commits/heads%2Ffeature"), commit);
            let fake =
                t::on(fake, "GET", &format!("{at}/branches/heads%2Ffeature"), found("branch"));
            let fake =
                Arc::new(t::on(fake, "GET", &format!("{at}/tags/heads%2Ffeature"), found("tag")));
            let argv = ["branch", "create", "topic", "-s", "heads/feature"];
            let result = t::run_captured(&argv, fake.clone(), t::checkout).0;
            assert_eq!(writes(&fake).is_empty(), refused, "{:?}", writes(&fake));
            if refused {
                let err = result.unwrap_err();
                assert_eq!(err.exit_code(), 2);
                let says = format!("pass refs/heads/feature or refs/{dir}/heads/feature");
                assert!(err.to_string().contains(&says), "{err}");
            } else {
                result.unwrap();
            }
        }
    }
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
    let text = forgejo_core::error::render::render(&err, forgejo_core::error::render::Color::Never);
    for list in ["fjo branch list -R o/r", "fjo tag list -R o/r"] {
        assert!(text.contains(list), "{text}");
    }
}

#[test]
fn a_new_rule_requires_a_review_and_allows_no_pushes() {
    let (result, _, fake) = run(&["branch", "protect", "feature"]);
    result.unwrap();
    insta::assert_json_snapshot!(t::body(&fake, "POST", "/api/v1/repos/o/r/branch_protections"), @r#"
    {
      "enable_push": false,
      "enable_push_whitelist": false,
      "enable_status_check": false,
      "required_approvals": 1,
      "rule_name": "feature"
    }
    "#);
}

/// A rule is a pattern
/// Forgejo applies to whatever branch is later pushed with that name, so a release branch can be
/// protected before it is cut.
#[test]
fn protect_a_branch_that_does_not_exist_yet() {
    let (result, _, fake) = run(&["branch", "protect", "nope"]);
    result.unwrap();
    assert_eq!(
        t::body(&fake, "POST", "/api/v1/repos/o/r/branch_protections")["rule_name"],
        json!("nope")
    );
}

/// On an existing rule only the named field is sent.
#[test]
fn protect_existing_rule_patches_only_named_fields() {
    let (result, _, fake) = run(&["branch", "protect", "main", "--required-approvals", "2"]);
    result.unwrap();
    assert_eq!(
        t::body(&fake, "PATCH", "/api/v1/repos/o/r/branch_protections/main"),
        json!({"required_approvals": 2})
    );
}

#[test]
fn add_and_remove_status_check_apply_to_the_current_set() {
    let (result, _, fake) = run(&[
        "branch",
        "protect",
        "main",
        "--add-status-check",
        "ci/test",
        "--remove-status-check",
        "ci/build",
    ]);
    result.unwrap();
    assert_eq!(
        t::body(&fake, "PATCH", "/api/v1/repos/o/r/branch_protections/main"),
        json!({"enable_status_check": true, "status_check_contexts": ["ci/test"]})
    );
}

#[test]
fn adding_a_pusher_turns_on_the_allow_list_with_me_resolved() {
    let (result, _, fake) = run(&["branch", "protect", "main", "--add-pusher", "@me"]);
    result.unwrap();
    assert_eq!(
        t::body(&fake, "PATCH", "/api/v1/repos/o/r/branch_protections/main"),
        json!({
            "enable_push": true,
            "enable_push_whitelist": true,
            "push_whitelist_usernames": ["tester"],
            "push_whitelist_teams": [],
        })
    );
}

#[test]
fn same_value_added_and_removed_is_refused_before_runtime() {
    let (result, _, fake) =
        run(&["branch", "protect", "main", "--add-pusher", "Alice", "--remove-pusher", "alice"]);
    assert_eq!(result.unwrap_err().exit_code(), 2);
    assert_eq!(fake.call_count(), 0);
}

/// A branch name with glob characters gets a rule for exactly that name.
#[test]
fn protect_branch_rule_name_escapes_globs() {
    let asked = std::sync::atomic::AtomicBool::new(false);
    let path = "/api/v1/repos/o/r/branches/feat%7Ba%2Cb%7D";
    let fake = Arc::new(t::on_fn(server(), "GET", path, move |_| {
        let again = asked.swap(true, std::sync::atomic::Ordering::Relaxed);
        Canned::json(200, ruled_by("feat{a,b}", if again { r"feat\{a,b\}" } else { "" }))
    }));
    let (result, _) =
        t::run_captured(&["branch", "protect", "feat{a,b}"], fake.clone(), t::checkout);
    result.unwrap();
    let body = t::body(&fake, "POST", "/api/v1/repos/o/r/branch_protections");
    assert_eq!(body["rule_name"], r"feat\{a,b\}");
}

#[test]
fn protect_already_protected_with_no_change_warns_and_sends_nothing() {
    let (result, out, fake) = run(&["branch", "protect", "main"]);
    result.unwrap();
    assert!(writes(&fake).is_empty(), "{:?}", writes(&fake));
    assert!(out.contains("rule\tmain"), "the rule is still shown: {out}");
}

#[test]
fn removing_from_a_rule_that_does_not_exist_is_refused_before_any_write() {
    let (result, _, fake) = run(&["branch", "protect", "feature", "--remove-status-check", "x"]);
    assert_eq!(result.unwrap_err().exit_code(), 2);
    assert!(writes(&fake).is_empty());
}

#[test]
fn a_team_on_a_user_owned_repository_is_refused_before_any_write() {
    let fake = t::on(
        server(),
        "GET",
        "/api/v1/orgs/o",
        Canned::json(404, r#"{"message":"org does not exist"}"#),
    );
    let fake =
        Arc::new(t::on(fake, "GET", "/api/v1/users/o", Canned::json(200, r#"{"login":"o"}"#)));
    let (result, _) = t::run_captured(
        &["branch", "protect", "main", "--add-pusher", "o/ops"],
        fake.clone(),
        t::checkout,
    );
    assert_eq!(result.unwrap_err().exit_code(), 2);
    assert!(writes(&fake).is_empty());
}

#[test]
fn unprotect_pattern_covered_branch_names_the_covering_rule() {
    let (result, _, fake) = run(&["branch", "unprotect", "release/1", "--yes"]);
    let err = result.unwrap_err();
    let text = forgejo_core::error::render::render(&err, forgejo_core::error::render::Color::Never);
    // The note wraps; the command in it is whole once the lines are joined.
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(joined.contains("fjo branch unprotect 'release/*' --host forge.test -R o/r"), "{text}");
    assert!(writes(&fake).is_empty());
}

#[test]
fn unprotect_two_with_one_missing_deletes_nothing() {
    let (result, _, fake) = run(&["branch", "unprotect", "main", "nope", "--yes"]);
    // A rule that does not exist is a usage error (2), and the only failure, so its code is kept.
    assert_eq!(result.unwrap_err().exit_code(), 2);
    assert!(writes(&fake).is_empty(), "{:?}", writes(&fake));
}

#[test]
fn unprotect_deletes_the_rule_by_its_name() {
    let (result, _, fake) = run(&["branch", "unprotect", "main", "--yes"]);
    result.unwrap();
    assert_eq!(writes(&fake), ["DELETE /api/v1/repos/o/r/branch_protections/main"]);
}

/// A server where `main`'s rule is `rule` instead of the default fixture's.
fn server_with_rule(rule: &str) -> FakeTransport {
    server_from(t::on(
        patching(t::transport(), "main", rule),
        "GET",
        "/api/v1/repos/o/r/branch_protections",
        Canned::json(200, format!("[{rule}]")),
    ))
}

fn with_main_rule(rule: &str) -> Arc<FakeTransport> {
    Arc::new(server_with_rule(rule))
}

const OPEN_RULE: &str = r#"{"rule_name":"main","enable_push":true,"enable_push_whitelist":false,"push_whitelist_usernames":["stale"],"push_whitelist_teams":["old"],"enable_status_check":false,"status_check_contexts":["stale/check"]}"#;

/// A switched-off list holds nothing. With pushes open to anyone with write access,
/// the names Forgejo kept in the disabled allow-list are not carried into the new one.
#[test]
fn adding_a_pusher_to_an_open_rule_starts_from_an_empty_list() {
    let fake = with_main_rule(OPEN_RULE);
    let (result, _) = t::run_captured(
        &["branch", "protect", "main", "--add-pusher", "alice"],
        fake.clone(),
        t::checkout,
    );
    result.unwrap();
    assert_eq!(
        t::body(&fake, "PATCH", "/api/v1/repos/o/r/branch_protections/main"),
        json!({
            "enable_push": true,
            "enable_push_whitelist": true,
            "push_whitelist_usernames": ["alice"],
            "push_whitelist_teams": [],
        })
    );
    let (result, _) = t::run_captured(
        &["branch", "protect", "main", "--add-status-check", "ci/x"],
        fake.clone(),
        t::checkout,
    );
    result.unwrap();
    let patches = t::calls(&fake, "PATCH", "/api/v1/repos/o/r/branch_protections/main");
    let body: serde_json::Value = serde_json::from_str(&patches[1].body_str()).unwrap();
    assert_eq!(body, json!({"enable_status_check": true, "status_check_contexts": ["ci/x"]}));
}

/// Removing a pusher from a rule that lets anyone with write access push would turn "anyone"
/// into "nobody"; removing one who is not listed changes nothing. Both are refused, unwritten.
#[test]
fn a_removal_that_closes_an_open_rule_or_changes_nothing_is_refused() {
    let open = with_main_rule(OPEN_RULE);
    let (result, _) = t::run_captured(
        &["branch", "protect", "main", "--remove-pusher", "stale"],
        open.clone(),
        t::checkout,
    );
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 2);
    assert!(err.to_string().contains("anyone with write access"), "{err}");
    assert!(writes(&open).is_empty(), "{:?}", writes(&open));

    let fake = fake();
    let (result, _) = t::run_captured(
        &["branch", "protect", "main", "--remove-pusher", "bob"],
        fake.clone(),
        t::checkout,
    );
    assert!(result.unwrap_err().to_string().contains("changes nothing"));
    let (result, _) = t::run_captured(
        &["branch", "protect", "main", "--remove-status-check", "nope"],
        fake.clone(),
        t::checkout,
    );
    assert!(result.unwrap_err().to_string().contains("changes nothing"));
    assert!(writes(&fake).is_empty(), "{:?}", writes(&fake));
}

/// A pattern is not a branch name. `--pattern 'feat{a,b}'` is a glob for `feata`
/// and `featb`; the rule `feat\{a,b\}` for the one branch `feat{a,b}` is another rule.
#[test]
fn a_pattern_never_finds_the_escaped_rule_of_a_branch() {
    let fake = with_main_rule(r#"{"rule_name":"feat\\{a,b\\}"}"#);
    let (result, _) = t::run_captured(
        &["branch", "protect", "--pattern", "feat{a,b}"],
        fake.clone(),
        t::checkout,
    );
    result.unwrap();
    assert_eq!(
        t::body(&fake, "POST", "/api/v1/repos/o/r/branch_protections")["rule_name"],
        "feat{a,b}"
    );
    assert!(
        t::calls(&fake, "PATCH", "/api/v1/repos/o/r/branch_protections/feat%5C%7Ba%2Cb%5C%7D")
            .is_empty()
    );
}

fn rendered(err: &forgejo_core::Error) -> String {
    let text = forgejo_core::error::render::render(err, forgejo_core::error::render::Color::Never);
    // A note wraps; the command in it is whole once the lines are joined.
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Bug this prevents: `branch protect main` where the stricter `**` protects it, and the new rule,
/// which wins, asking for less.
#[test]
fn a_branch_a_glob_protects_gets_no_rule_of_its_own_unasked() {
    for argv in [
        &["branch", "protect", "release/1"][..],
        &["branch", "protect", "release/1", "--required-approvals", "1"],
        // Without a glob character it is that branch's rule.
        &["branch", "protect", "--pattern", "release/1"],
        // The branch need not be there yet.
        &["branch", "protect", "release/9"],
    ] {
        let missing = Canned::json(404, r#"{"message":"branch does not exist"}"#);
        let fake = t::on(server(), "GET", "/api/v1/repos/o/r/branches/release%2F9", missing);
        let fake = Arc::new(fake);
        let err = t::run_captured(argv, fake.clone(), t::checkout).0.expect_err("covered");
        assert_eq!(err.exit_code(), 2, "{argv:?}");
        let text = rendered(&err);
        let edit = "fjo branch protect --host forge.test -R o/r --pattern 'release/*'";
        assert!(text.contains(edit) && text.contains("--separate-rule"), "{text}");
        assert!(writes(&fake).is_empty(), "{argv:?}: {:?}", writes(&fake));
    }
}

/// A rule made on purpose starts where the one it replaces was, whatever no flag of this command
/// names, and a flag changes what it says.
#[test]
fn a_separate_rule_starts_from_the_settings_of_the_covering_one() {
    let strict = RELEASE_RULE.replace(
        '{',
        r#"{"enable_status_check":true,"block_on_rejected_reviews":true,"require_signed_commits":true,"apply_to_admins":true,"block_on_outdated_branch":true,"ignore_stale_approvals":true,"block_on_official_review_requests":true,"protected_file_patterns":"*.lock","unprotected_file_patterns":"docs/*","push_whitelist_deploy_keys":true,"enable_merge_whitelist":true,"merge_whitelist_usernames":["bob"],"merge_whitelist_teams":["core"],"enable_approvals_whitelist":true,"approvals_whitelist_username":["carol"],"approvals_whitelist_teams":["qa"],"#,
    );
    let strict =
        strict.replace(r#""status_check_contexts":[]"#, r#""status_check_contexts":["ci"]"#);
    let sent = |argv: &[&str]| {
        let fake = with_main_rule(&strict);
        let argv = [&["branch", "protect", "release/1", "--separate-rule"], argv].concat();
        t::run_captured(&argv, fake.clone(), t::checkout).0.unwrap();
        t::body(&fake, "POST", "/api/v1/repos/o/r/branch_protections")
    };
    let mut want: serde_json::Value = serde_json::from_str(&strict).unwrap();
    want["rule_name"] = json!("release/1");
    want["dismiss_stale_approvals"] = json!(false);
    assert_eq!(sent(&[]), want);

    want["required_approvals"] = json!(3);
    want["push_whitelist_usernames"] = json!(["alice", "tester"]);
    want["push_whitelist_teams"] = json!([]);
    let flags = ["--required-approvals", "3", "--add-pusher", "@me", "--remove-pusher", "o/ops"];
    let org = t::on(t::transport(), "GET", "/api/v1/orgs/o", Canned::json(200, r#"{"id":1}"#));
    let rules = Canned::json(200, format!("[{strict}]"));
    let fake = t::on(org, "GET", "/api/v1/repos/o/r/branch_protections", rules);
    let fake = Arc::new(server_from(fake));
    let argv = [&["branch", "protect", "release/1", "--separate-rule"], &flags[..]].concat();
    t::run_captured(&argv, fake.clone(), t::checkout).0.unwrap();
    assert_eq!(t::body(&fake, "POST", "/api/v1/repos/o/r/branch_protections"), want);

    let (result, _, fake) = run(&["branch", "protect", "--pattern", "x*", "--separate-rule"]);
    assert_eq!(result.unwrap_err().exit_code(), 2);
    assert_eq!(fake.call_count(), 0);
}

/// Bug this prevents: a rule for `release-{a}` made and reported, and never applied: escaped, its
/// name is a glob as well, and Forgejo goes by the older one.
#[test]
fn a_rule_an_older_glob_comes_before_is_refused_even_on_request() {
    for name in ["release/{a}", "release/a}"] {
        let missing = Canned::json(404, r#"{"message":"branch does not exist"}"#);
        let path = format!(
            "/api/v1/repos/o/r/branches/{}",
            forgejo_core::http::encode::seg(name).unwrap()
        );
        let fake = Arc::new(t::on(server(), "GET", &path, missing));
        let argv = ["branch", "protect", name, "--separate-rule"];
        let err = t::run_captured(&argv, fake.clone(), t::checkout).0.expect_err("never applied");
        assert_eq!(err.exit_code(), 2);
        let text = rendered(&err);
        assert!(text.contains("older release/* wins") && text.contains("--pattern"), "{text}");
        assert!(writes(&fake).is_empty(), "{:?}", writes(&fake));
    }
}

/// Bug this prevents: being told that a rule of its own would be a glob, when there is that rule
/// already and it is the one that never applies.
#[test]
fn a_rule_there_is_that_never_applies_is_said_to() {
    let own = MAIN_RULE.replace(r#""main""#, r#""release/\\{a\\}""#);
    let rules = Canned::json(200, format!("[{RELEASE_RULE},{own}]"));
    let fake = t::on(t::transport(), "GET", "/api/v1/repos/o/r/branch_protections", rules);
    let path = "/api/v1/repos/o/r/branches/release%2F%7Ba%7D";
    let there = Canned::json(200, ruled_by("release/{a}", "release/*"));
    let fake = Arc::new(server_from(t::on(fake, "GET", path, there)));
    for flags in [&["--separate-rule"][..], &["--required-approvals", "2"]] {
        let argv = [&["branch", "protect", "release/{a}"], flags].concat();
        let err = t::run_captured(&argv, fake.clone(), t::checkout).0.expect_err("never applies");
        assert_eq!(err.exit_code(), 2, "{}", rendered(&err));
        let text = rendered(&err);
        for says in [r"rule release/\{a\}", "never applies", "release/* comes first", "--pattern"] {
            assert!(text.contains(says), "{says}: {text}");
        }
    }
    assert!(writes(&fake).is_empty(), "{:?}", writes(&fake));
}

/// Bug this prevents: "Protected feature" for a rule Forgejo does not apply to `feature`, because
/// another was made meanwhile or reads differently than `fjo` thought.
#[test]
fn a_rule_the_server_does_not_apply_is_partly_done() {
    for (rule, why) in [("feat*", "applies the rule feat* to feature"), ("", "is not protected")] {
        let asked = std::sync::atomic::AtomicBool::new(false);
        let path = "/api/v1/repos/o/r/branches/feature";
        let fake = t::on_fn(t::transport(), "GET", path, move |_| {
            let again = asked.swap(true, std::sync::atomic::Ordering::Relaxed);
            Canned::json(200, ruled_by("feature", if again { rule } else { "" }))
        });
        let fake = Arc::new(server_from(fake));
        let argv = ["branch", "protect", "feature"];
        let err = t::run_captured(&argv, fake.clone(), t::checkout).0.expect_err("not applied");
        assert_eq!(err.exit_code(), 1);
        let text = rendered(&err);
        assert!(text.contains("the rule feature was created") && text.contains(why), "{text}");
        let undo = "fjo branch unprotect feature --host forge.test -R o/r";
        assert!(text.contains(undo), "{text}");
        assert!(text.contains("see how it is now: fjo branch view feature --host"), "{text}");
        assert_eq!(writes(&fake).len(), 1);
    }
}

/// Bug this prevents: a second rule `main` beside `Main`, which Forgejo applies to `main` already,
/// and `protection view main` finding none. `unprotect` alone takes the exact name.
#[test]
fn a_plain_rule_is_found_whatever_its_case() {
    let upper = MAIN_RULE.replace(r#""main""#, r#""Main""#);
    let fake = t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/branches/main",
        Canned::json(200, ruled_by("main", "Main")),
    );
    let missing = Canned::json(404, r#"{"message":"branch does not exist"}"#);
    let fake = t::on(fake, "GET", "/api/v1/repos/o/r/branches/MAIN", missing);
    let path = "/api/v1/repos/o/r/branch_protections/Main";
    let fake = patching(fake, "Main", &upper);
    let fake = t::on(fake, "DELETE", path, t::empty());
    let rules = Canned::json(200, format!("[{RELEASE_RULE},{upper}]"));
    let fake = t::on(fake, "GET", "/api/v1/repos/o/r/branch_protections", rules);
    let fake = Arc::new(server_from(fake));
    for argv in [
        &["branch", "protect", "main", "--required-approvals", "2"][..],
        &["branch", "protect", "--pattern", "MAIN", "--required-approvals", "2"],
        &["branch", "protection", "view", "main"],
        &["branch", "unprotect", "Main", "--yes"],
    ] {
        let (result, _) = t::run_captured(argv, fake.clone(), t::checkout);
        result.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
    }
    assert_eq!(
        writes(&fake),
        [format!("PATCH {path}"), format!("PATCH {path}"), format!("DELETE {path}")]
    );
}

/// Two names for one target act once.
#[test]
fn duplicate_targets_act_once() {
    let (result, _, fake) = run(&["branch", "protect", "feature", "feature"]);
    result.unwrap();
    assert_eq!(writes(&fake), ["POST /api/v1/repos/o/r/branch_protections"]);

    // Forgejo compares names ignoring case, so this is one rule as well.
    let there = Canned::json(200, ruled_by("Feature", ""));
    let fake = t::on(server(), "GET", "/api/v1/repos/o/r/branches/Feature", there);
    let fake = Arc::new(fake);
    let argv = ["branch", "protect", "feature", "Feature"];
    t::run_captured(&argv, fake.clone(), t::checkout).0.unwrap();
    assert_eq!(writes(&fake).len(), 1, "{:?}", writes(&fake));

    let fake = Arc::new(t::on(
        server_with_rule(r#"{"rule_name":"feat\\{a,b\\}"}"#),
        "DELETE",
        "/api/v1/repos/o/r/branch_protections/feat%5C%7Ba%2Cb%5C%7D",
        t::empty(),
    ));
    let (result, _) = t::run_captured(
        &["branch", "unprotect", "feat{a,b}", r"feat\{a,b\}", "--yes"],
        fake.clone(),
        t::checkout,
    );
    result.unwrap();
    assert_eq!(writes(&fake).len(), 1, "{:?}", writes(&fake));

    let (result, _, fake) = run(&["branch", "delete", "feature", "feature", "--yes"]);
    result.unwrap();
    assert_eq!(writes(&fake), ["DELETE /api/v1/repos/o/r/branches/feature"]);
}

/// A protected branch is refused before any is deleted, naming the rule and that it covers more.
#[test]
fn delete_refuses_a_protected_branch_and_names_its_rule() {
    let (result, _, fake) = run(&["branch", "delete", "feature", "release/1", "--yes"]);
    let text = forgejo_core::error::render::render(
        &result.unwrap_err(),
        forgejo_core::error::render::Color::Never,
    );
    // The note wraps; the command in it is whole once the lines are joined.
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(joined.contains("fjo branch unprotect 'release/*' --host forge.test -R o/r"), "{text}");
    assert!(joined.contains("not only this one"), "{text}");
    assert!(writes(&fake).is_empty(), "{:?}", writes(&fake));
}

/// One reading of required checks. Checks switched off are "not required" in the
/// branch view and the rule list alike, whatever contexts the server still keeps.
#[test]
fn switched_off_checks_read_not_required_everywhere() {
    let fake = t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/branches/main",
        Canned::json(
            200,
            branch("main", true).replace(
                r#""status_check_contexts":[]"#,
                r#""enable_status_check":false,"status_check_contexts":["stale/check"]"#,
            ),
        ),
    );
    let fake = Arc::new(server_from(t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/branch_protections",
        Canned::json(200, format!("[{OPEN_RULE}]")),
    )));
    for argv in [&["branch", "view", "main"][..], &["branch", "protection", "list"][..]] {
        let (result, out) = t::run_captured(argv, fake.clone(), t::checkout);
        result.unwrap();
        assert!(out.contains("not required") && !out.contains("stale/check"), "{argv:?}: {out}");
    }
}

/// Checks that are on with none named are every check there is. Bug this prevents: `-` for them,
/// and `--add-status-check ci/build` silently requiring that one alone.
#[test]
fn every_check_is_not_narrowed_to_one_unasked() {
    let all = MAIN_RULE.replace(r#"["ci/build"]"#, "[]");
    let protect = |argv: &[&str]| {
        let fake = with_main_rule(&all);
        let argv = [&["branch", "protect", "main"], argv].concat();
        let result = t::run_captured(&argv, fake.clone(), t::checkout).0;
        (result, fake)
    };
    let sent = |argv: &[&str]| {
        let (result, fake) = protect(argv);
        result.unwrap();
        t::body(&fake, "PATCH", "/api/v1/repos/o/r/branch_protections/main")
    };
    let add = ["--add-status-check", "ci/build"];
    for (argv, says) in [
        (&add[..], "all -> ci/build"),
        (&["--remove-status-check", "ci/build"], "requires every status check"),
    ] {
        let (result, fake) = protect(argv);
        let err = result.unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains(says), "{err}");
        assert!(writes(&fake).is_empty(), "{:?}", writes(&fake));
    }
    let checks = |c: &[&str]| json!({"enable_status_check": true, "status_check_contexts": c});
    assert_eq!(sent(&[&add[..], &["--replace-all-checks"]].concat()), checks(&["ci/build"]));
    assert_eq!(
        sent(&[&add[..], &["--add-status-check", "*"]].concat()),
        checks(&["ci/build", "*"])
    );
    // Another setting leaves them alone.
    assert_eq!(sent(&["--required-approvals", "2"]), json!({"required_approvals": 2}));

    for argv in [&["branch", "protection", "list"][..], &["branch", "protection", "view", "main"]] {
        let (result, out) = t::run_captured(argv, with_main_rule(&all), t::checkout);
        result.unwrap();
        assert!(out.contains("\tall\n"), "{out}");
    }
}

/// A check named twice is required once.
#[test]
fn a_new_rule_requires_each_check_once() {
    let (result, _, fake) = run(&[
        "branch",
        "protect",
        "feature",
        "--add-status-check",
        "ci/x",
        "--add-status-check",
        "ci/x",
    ]);
    result.unwrap();
    let body = t::body(&fake, "POST", "/api/v1/repos/o/r/branch_protections");
    assert_eq!(body["status_check_contexts"], json!(["ci/x"]));
}

/// `@me` and the login it is cancel out, refused before any write.
#[test]
fn me_added_and_my_login_removed_is_refused() {
    let (result, _, fake) =
        run(&["branch", "protect", "main", "--add-pusher", "@me", "--remove-pusher", "tester"]);
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 2);
    assert!(err.to_string().contains("cancel out"), "{err}");
    assert!(writes(&fake).is_empty());
}

/// A deploy key on the allow-list is somebody: taking the last user off it must not close the
/// branch to the key as well.
#[test]
fn removing_the_last_pusher_keeps_a_deploy_key_pushing() {
    let rule = RELEASE_RULE.replace("release/*", "main").replace(r#"["ops"]"#, "[]");
    let keyed = rule.replace('{', r#"{"push_whitelist_deploy_keys":true,"#);
    let sent = |rule: &str| {
        let fake = with_main_rule(rule);
        let argv = ["branch", "protect", "main", "--remove-pusher", "alice"];
        t::run_captured(&argv, fake.clone(), t::checkout).0.unwrap();
        t::body(&fake, "PATCH", "/api/v1/repos/o/r/branch_protections/main")
    };
    let body = |push: bool| {
        json!({
            "enable_push": push,
            "enable_push_whitelist": push,
            "push_whitelist_usernames": [],
            "push_whitelist_teams": [],
        })
    };
    assert_eq!(sent(&rule), body(false));
    assert_eq!(sent(&keyed), body(true));
    let (result, out) = t::run_captured(
        &["branch", "protection", "view", "main"],
        with_main_rule(&keyed),
        t::checkout,
    );
    result.unwrap();
    assert!(out.contains("direct pushes\talice, deploy keys\n"), "{out}");
}

/// Forgejo keeps a required check it cannot read as a pattern, and then requires nothing for it.
#[test]
fn a_check_forgejo_would_not_require_is_refused() {
    for check in ["ci/[", " "] {
        let (result, _, fake) = run(&["branch", "protect", "main", "--add-status-check", check]);
        assert_eq!(result.unwrap_err().exit_code(), 2, "{check:?}");
        assert_eq!(fake.call_count(), 0);
    }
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
        &["branch", "protect", "feature"],
        &["branch", "protect", "main", "--required-approvals", "2", "--json", "rule_name"],
        &["branch", "protect", "--json"],
        &["branch", "unprotect", "main", "--yes"],
        &["branch", "protection", "list"],
        &["branch", "protection", "list", "--json", "rule_name,required_approvals"],
        &["branch", "protection", "list", "--json"],
        &["branch", "protection", "view", "release/*"],
        &["branch", "protection", "view", "main", "--jq", ".status_check_contexts"],
        &["branch", "protection", "view", "nope"],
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
    let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/branches/stuck", broken());
    let stuck = Canned::json(200, branch("stuck", false));
    let fake = t::on(fake, "GET", "/api/v1/repos/o/r/branches/stuck", stuck);
    let fake = Arc::new(fake);
    let delete =
        |b: &str| t::run_captured(&["branch", "delete", b, "--yes"], fake.clone(), t::checkout).0;
    delete("racy").unwrap();
    assert_eq!(delete("stuck").unwrap_err().exit_code(), 7);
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

/// Bug this prevents: `main` renamed to `v{1,2}`, and its rule, renamed with it, a glob for `v1` and
/// `v2` that leaves the branch open.
#[test]
fn a_rename_that_would_make_the_rule_a_glob_is_refused() {
    let (result, _, fake) = run(&["branch", "rename", "main", "v{1,2}"]);
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 2);
    let text = rendered(&err);
    assert!(text.contains("fjo branch protect 'v{1,2}'"), "{text}");
    assert!(writes(&fake).is_empty(), "{:?}", writes(&fake));

    let (result, _, fake) = run(&["branch", "rename", "feature", "v{1,2}"]);
    result.unwrap();
    assert_eq!(writes(&fake).len(), 1, "a branch without a rule");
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
    let tracking = |git: FakeGit, remote: &str, merge: &str| {
        git.with_rev("refs/heads/feature")
            .with_config("branch.feature.remote", remote)
            .with_config("branch.feature.merge", merge)
    };
    let here = |git: FakeGit| super::write::rename_here(&git, &t::here("o", "r"), &args);
    assert_eq!(
        here(tracking(fork(), "upstream", "refs/heads/feature")).as_deref(),
        Some(
            r"git branch -m feature 'it'\''s' && git fetch --prune upstream && git branch -u 'upstream/it'\''s' 'it'\''s'"
        )
    );
    assert_eq!(here(fork()), None, "a checkout without the branch");
    let own = here(tracking(fork(), "origin", "refs/heads/feature"));
    assert_eq!(own, None, "the fork's branch of that name");
    let other = here(tracking(fork(), "upstream", "refs/heads/main"));
    assert_eq!(other, None, "a branch that tracks another one");
    assert_eq!(here(fork().with_rev("refs/heads/feature")), None, "one that tracks none");
    let other = FakeGit::repo().with_remote("origin", "https://git.example.org/me/r.git");
    assert_eq!(here(tracking(other, "origin", "refs/heads/feature")), None, "another repository's");
}

/// Bug this prevents: `--add-pusher` taking somebody off the allow-list whom Forgejo keeps on it
/// and does not show, with nothing said.
#[test]
fn changing_an_allow_list_warns_about_the_names_forgejo_hides() {
    let said = |rule: &str, argv: &[&str]| {
        let (result, said) = t::run_said(
            &[&["branch", "protect"], argv].concat(),
            with_main_rule(rule),
            t::checkout,
        );
        result.unwrap();
        said.contains("does not show the names on an allow-list")
    };
    let listed = OPEN_RULE.replace(r#"whitelist":false"#, r#"whitelist":true"#);
    assert!(said(&listed, &["main", "--add-pusher", "alice"]));
    assert!(said(&listed, &["main", "--remove-pusher", "stale"]));
    assert!(!said(&listed, &["main", "--required-approvals", "2"]), "the list is not sent");
    assert!(!said(OPEN_RULE, &["main", "--add-pusher", "alice"]), "nobody is on a list yet");
}

#[test]
fn a_pusher_forgejo_left_out_is_named() {
    let argv = ["branch", "protect", "main", "--add-pusher", "bob", "--add-pusher", "tester"];
    let answer = MAIN_RULE
        .replace(r#"usernames":[]"#, r#"usernames":["Tester"]"#)
        .replace(r#""enable_push":false"#, r#""enable_push":true,"enable_push_whitelist":true"#);
    let patch = "/api/v1/repos/o/r/branch_protections/main";
    let fake = server_from(t::on(t::transport(), "PATCH", patch, Canned::json(200, answer)));
    let (result, said) = t::run_said(&argv, Arc::new(fake), t::checkout);
    result.unwrap();
    assert!(said.contains("the allow-list of main that Forgejo answered with"), "{said}");
    assert!(said.contains("does not have bob; a user needs write access"), "{said}");
    assert!(!said.contains("does not have tester"), "{said}");
}

#[test]
fn protecting_a_branch_that_is_not_there_yet_says_so() {
    let (result, said) = t::run_said(&["branch", "protect", "nope"], fake(), t::checkout);
    result.unwrap();
    assert!(said.contains("o/r has no branch nope yet"), "{said}");
    let (result, said) = t::run_said(&["branch", "protect", "feature"], fake(), t::checkout);
    result.unwrap();
    assert!(!said.contains("yet"), "{said}");
}

/// Bug this prevents: "Updated the protection", exit 0, for a server that kept a setting as it was.
#[test]
fn a_rule_that_came_back_otherwise_than_asked_is_an_error() {
    let argv =
        ["branch", "protect", "main", "--required-approvals", "2", "--dismiss-stale-approvals"];
    let kept = MAIN_RULE.replacen('{', r#"{"dismiss_stale_approvals":true,"#, 1);
    let patch = "/api/v1/repos/o/r/branch_protections/main";
    let fake = server_from(t::on(t::transport(), "PATCH", patch, Canned::json(200, kept)));
    let (result, _) = t::run_captured(&argv, Arc::new(fake), t::checkout);
    let text = rendered(&result.unwrap_err());
    assert!(text.contains("other settings: required_approvals is 1"), "{text}");
    assert!(text.contains("fjo branch protection view main"), "{text}");
}

/// Bug this prevents: "Created", exit 0, for one the server put on another commit.
#[test]
fn one_created_at_another_commit_than_asked_is_an_error() {
    let other = "0123456789abcdef0123456789abcdef01234567";
    let made = Canned::json(201, branch("topic", false).replace(SHA, other));
    let fake = server_from(t::on(t::transport(), "POST", "/api/v1/repos/o/r/branches", made));
    let (result, _) = t::run_captured(
        &["branch", "create", "topic", "--source", "v1.2"],
        Arc::new(fake),
        t::checkout,
    );
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 1, "{err}");
    let text = forgejo_core::error::render::render(&err, forgejo_core::error::render::Color::Never);
    assert!(text.contains(other) && text.contains(SHA), "{text}");
}
