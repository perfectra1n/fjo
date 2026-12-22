//! `fjo tag`, whole command lines against a fake server.

use std::sync::Arc;

use forgejo_core::http::FakeTransport;
use forgejo_core::http::transport::Canned;
use serde_json::json;

use crate::cmd::support::testing as t;

const SHA: &str = "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed";

fn tag(name: &str, message: &str) -> String {
    format!(r#"{{"name":"{name}","id":"{SHA}","message":"{message}","commit":{{"sha":"{SHA}"}}}}"#)
}

const V_RULE: &str =
    r#"{"id":7,"name_pattern":"v*","whitelist_usernames":["alice"],"whitelist_teams":[]}"#;

fn server() -> FakeTransport {
    server_from(t::transport())
}

/// [`server`], on top of `fake`: a route `fake` already answers wins, so a test overrides one by
/// registering it first.
fn server_from(fake: FakeTransport) -> FakeTransport {
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/git/commits/main",
        Canned::json(200, r#"{"sha":"f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed"}"#),
    );
    let gone = Canned::json(404, r#"{"message":"The target couldn't be found."}"#);
    let fake = t::on(fake, "GET", "/api/v1/repos/o/r/tags/main", gone);
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/settings/api",
        Canned::json(200, r#"{"max_response_items":50}"#),
    );
    let fake = t::on_fn(fake, "GET", "/api/v1/repos/o/r/tags", |c| {
        t::paged(c, &format!("[{},{}]", tag("v2", "Second\\n\\nmore"), tag("v1", "")))
    });
    let fake = t::on_fn(fake, "GET", "/api/v1/repos/o/empty/tags", |c| t::paged(c, "[]"));
    let fake = t::on(fake, "GET", "/api/v1/repos/o/r/tags/v1", Canned::json(200, tag("v1", "")));
    let fake =
        t::on(fake, "GET", "/api/v1/repos/o/r/tags/v2", Canned::json(200, tag("v2", "Second")));
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/tags/nope",
        Canned::json(404, r#"{"message":"tag does not exist"}"#),
    );
    let fake = t::on(fake, "POST", "/api/v1/repos/o/r/tags", Canned::json(201, tag("v3", "")));
    let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/tags/v1", t::empty());
    let fake = t::on(
        fake,
        "DELETE",
        "/api/v1/repos/o/r/tags/v2",
        Canned::json(409, r#"{"message":"tag is used by a release"}"#),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/tag_protections",
        Canned::json(200, format!("[{V_RULE}]")),
    );
    let fake = t::on(
        fake,
        "POST",
        "/api/v1/repos/o/r/tag_protections",
        Canned::json(201, r#"{"id":8,"name_pattern":"release-*","whitelist_usernames":["bob"]}"#),
    );
    let fake = t::on(
        fake,
        "PATCH",
        "/api/v1/repos/o/r/tag_protections/7",
        Canned::json(200, r#"{"id":7,"name_pattern":"v*","whitelist_usernames":["alice","bob"]}"#),
    );
    t::on(fake, "DELETE", "/api/v1/repos/o/r/tag_protections/7", t::empty())
}

fn run(argv: &[&str]) -> (forgejo_core::Result<()>, String, Arc<FakeTransport>) {
    let fake = Arc::new(server());
    let (result, out) = t::run_captured(argv, fake.clone(), t::checkout);
    (result, out, fake)
}

fn writes(fake: &FakeTransport) -> Vec<String> {
    t::requests(fake).into_iter().filter(|r| !r.starts_with("GET ")).collect()
}

#[test]
fn create_lightweight_sends_no_message() {
    let (result, _, fake) = run(&["tag", "create", "v3"]);
    result.unwrap();
    assert_eq!(t::body(&fake, "POST", "/api/v1/repos/o/r/tags"), json!({"tag_name": "v3"}));

    let (result, _, fake) = run(&["tag", "create", "v3", "--target", "main", "--message", "three"]);
    result.unwrap();
    assert_eq!(
        t::body(&fake, "POST", "/api/v1/repos/o/r/tags"),
        json!({"tag_name": "v3", "target": SHA, "message": "three"})
    );
}

/// Bug this prevents: a tag on the commit of the tag `v1` when the branch `v1` was meant.
#[test]
fn create_at_a_name_a_branch_and_a_tag_have_is_refused() {
    let at = "/api/v1/repos/o/r";
    let tip = r#"{"name":"v1","commit":{"id":"0123456789abcdef0123456789abcdef01234567"}}"#;
    let fake = t::on(server(), "GET", &format!("{at}/branches/v1"), Canned::json(200, tip));
    let found = Canned::json(200, format!(r#"{{"sha":"{SHA}"}}"#));
    let fake = Arc::new(t::on(fake, "GET", &format!("{at}/git/commits/v1"), found));
    let argv = ["tag", "create", "v3", "--target", "v1"];
    let err = t::run_captured(&argv, fake.clone(), t::checkout).0.unwrap_err();
    assert_eq!(err.exit_code(), 2);
    assert!(err.to_string().contains("pass heads/v1 or tags/v1"), "{err}");
    assert!(writes(&fake).is_empty(), "{:?}", writes(&fake));
}

#[test]
fn create_refuses_an_empty_message() {
    let (result, _, fake) = run(&["tag", "create", "v3", "--message", ""]);
    assert_eq!(result.unwrap_err().exit_code(), 2);
    assert_eq!(fake.call_count(), 0);
}

#[test]
fn delete_with_a_release_hints_release_delete() {
    let (result, _, _) = run(&["tag", "delete", "v2", "--yes"]);
    let err = result.unwrap_err();
    let text = forgejo_core::error::render::render(&err, forgejo_core::error::render::Color::Never);
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        joined.contains("fjo release delete v2 --host forge.test -R o/r --cleanup-tag"),
        "{text}"
    );
    assert!(text.contains("tag is used by a release"), "the server's words stay: {text}");
}

#[test]
fn delete_two_with_one_missing_deletes_nothing() {
    let (result, _, fake) = run(&["tag", "delete", "v1", "nope", "--yes"]);
    // The one failure is a missing tag, so the command exits as one would (5).
    assert_eq!(result.unwrap_err().exit_code(), 5);
    assert!(writes(&fake).is_empty(), "{:?}", writes(&fake));
}

/// A rule that allows nobody blocks everybody.
#[test]
fn protect_new_rule_without_allowed_is_refused_before_any_write() {
    let (result, _, fake) = run(&["tag", "protect", "release-*"]);
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 2);
    assert!(err.to_string().contains("--add-allowed"), "{err}");
    assert!(writes(&fake).is_empty());

    // Emptying an existing rule is refused the same way.
    let (result, _, fake) = run(&["tag", "protect", "v*", "--remove-allowed", "alice"]);
    assert!(
        result.unwrap_err().to_string().contains("fjo tag unprotect 'v*' --host forge.test -R o/r")
    );
    assert!(writes(&fake).is_empty());
}

#[test]
fn protect_creates_a_rule_with_its_allow_list() {
    let (result, _, fake) = run(&["tag", "protect", "release-*", "--add-allowed", "bob"]);
    result.unwrap();
    assert_eq!(
        t::body(&fake, "POST", "/api/v1/repos/o/r/tag_protections"),
        json!({"name_pattern": "release-*", "whitelist_usernames": ["bob"], "whitelist_teams": []})
    );
}

#[test]
fn protect_existing_rule_adds_to_the_allow_list() {
    let (result, _, fake) = run(&["tag", "protect", "v*", "--add-allowed", "bob"]);
    result.unwrap();
    assert_eq!(
        t::body(&fake, "PATCH", "/api/v1/repos/o/r/tag_protections/7"),
        json!({"whitelist_usernames": ["alice", "bob"], "whitelist_teams": []})
    );
}

#[test]
fn unprotect_resolves_pattern_to_id() {
    let (result, _, fake) = run(&["tag", "unprotect", "v*", "--yes"]);
    result.unwrap();
    assert_eq!(writes(&fake), ["DELETE /api/v1/repos/o/r/tag_protections/7"]);
}

/// Bug this prevents: the regular expression `//` taken for a URL, so that no command could make
/// the rule, or remove the one there is.
#[test]
fn an_expression_that_starts_with_two_slashes_is_no_url() {
    for pattern in ["//", "//v.*/", "/a://b/"] {
        let rule = V_RULE.replace(r#""v*""#, &format!("{pattern:?}"));
        let rules = Canned::json(200, format!("[{rule}]"));
        let fake = t::on(t::transport(), "GET", "/api/v1/repos/o/r/tag_protections", rules);
        let fake = Arc::new(server_from(fake));
        for argv in [
            &["tag", "protect", pattern, "--add-allowed", "bob"][..],
            &["tag", "unprotect", pattern, "--yes"],
        ] {
            t::run_captured(argv, fake.clone(), t::checkout)
                .0
                .unwrap_or_else(|e| panic!("{argv:?}: {e}"));
        }
        assert_eq!(writes(&fake).len(), 2, "{:?}", writes(&fake));
    }
    // A URL is one still, and its password is not repeated.
    let argv = ["fjo", "tag", "unprotect", "https://bob:hunter2@h.test/o/r"].map(Into::into);
    let e = crate::cli::Parsed::from_argv(&argv).err().expect("a URL");
    assert!(!format!("{e:?}").contains("hunter2"));
}

#[test]
fn unprotect_unknown_pattern_lists_the_patterns_there_are() {
    let (result, _, fake) = run(&["tag", "unprotect", "x*", "--yes"]);
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 2);
    assert!(err.to_string().contains("it has: v*"), "{err}");
    assert!(writes(&fake).is_empty());
}

/// Two names for one tag, or one rule, act once.
#[test]
fn duplicate_targets_act_once() {
    let (result, _, fake) = run(&["tag", "delete", "v1", "v1", "--yes"]);
    result.unwrap();
    assert_eq!(writes(&fake), ["DELETE /api/v1/repos/o/r/tags/v1"]);
    let (result, _, fake) = run(&["tag", "unprotect", "v*", "v*", "--yes"]);
    result.unwrap();
    assert_eq!(writes(&fake), ["DELETE /api/v1/repos/o/r/tag_protections/7"]);
}

/// Removing somebody who is not on the allow-list changes nothing, and is refused.
#[test]
fn removing_someone_not_allowed_is_refused() {
    let (result, _, fake) =
        run(&["tag", "protect", "v*", "--remove-allowed", "bob", "--add-allowed", "carol"]);
    assert!(result.unwrap_err().to_string().contains("changes nothing"));
    assert!(writes(&fake).is_empty());
}

/// Who may make a protected tag is a rule's to say, and Forgejo's 422 does not say where it is.
#[test]
fn a_protected_tag_points_at_the_rules() {
    let refused = || Canned::json(422, r#"{"message":"user not allowed to create protected tag"}"#);
    let fake = t::on(t::transport(), "POST", "/api/v1/repos/o/r/tags", refused());
    let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/tags/v1", refused());
    let fake = Arc::new(server_from(fake));
    for argv in [&["tag", "create", "v3"][..], &["tag", "delete", "v1", "--yes"][..]] {
        let err = t::run_captured(argv, fake.clone(), t::checkout).0.unwrap_err();
        let color = forgejo_core::error::render::Color::Never;
        let text = forgejo_core::error::render::render(&err, color);
        assert!(text.contains("fjo tag protection list --host forge.test -R o/r"), "{text}");
        assert!(text.contains("not allowed"), "{text}");
    }
}

/// A tag's message is a block with its lines kept, and on a terminal without its escapes.
#[test]
fn a_tag_message_keeps_its_lines() {
    let hostile = || {
        let hostile = Canned::json(200, tag("v1", "line one\\nline\\u001b two"));
        let fake = t::on(t::transport(), "GET", "/api/v1/repos/o/r/tags/v1", hostile);
        Arc::new(server_from(fake))
    };
    let (result, out) = t::run_captured(&["tag", "view", "v1"], hostile(), t::checkout);
    result.unwrap();
    assert!(out.ends_with("\nline one\nline\x1b two\n"), "{out:?}");
}

/// A `--target` nothing has is the ref that is missing, not the tag being made; it is looked up
/// before the tag is.
#[test]
fn create_at_a_missing_target_names_the_target() {
    let fake = Arc::new(server_from(t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/git/commits/nope",
        Canned::json(404, r#"{"message":"object does not exist"}"#),
    )));
    let (result, _) =
        t::run_captured(&["tag", "create", "v9", "--target", "nope"], fake.clone(), t::checkout);
    assert!(t::calls(&fake, "POST", "/api/v1/repos/o/r/tags").is_empty());
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 5);
    assert!(err.to_string().contains("ref nope"), "{err}");
    let text = forgejo_core::error::render::render(&err, forgejo_core::error::render::Color::Never);
    for list in ["fjo branch list -R o/r", "fjo tag list -R o/r"] {
        assert!(text.contains(list), "{text}");
    }
}

/// `@me` added and the same login removed cancel out, refused before any write.
#[test]
fn me_allowed_and_my_login_removed_is_refused() {
    let fake =
        Arc::new(t::on(server(), "GET", "/api/v1/user", Canned::json(200, r#"{"login":"alice"}"#)));
    let (result, _) = t::run_captured(
        &["tag", "protect", "v*", "--add-allowed", "@me", "--remove-allowed", "alice"],
        fake.clone(),
        t::checkout,
    );
    assert!(result.unwrap_err().to_string().contains("cancel out"));
    assert!(writes(&fake).is_empty());
}

/// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty list, per leaf.
#[test]
fn every_leaf_in_every_output_mode() {
    let fake = Arc::new(server());
    let runs: &[&[&str]] = &[
        &["tag", "list"],
        &["tag", "list", "--json", "name"],
        &["tag", "list", "--jq", ".[].name"],
        &["tag", "list", "--json"],
        &["tag", "list", "-R", "o/empty"],
        &["tag", "list", "-R", "o/empty", "--json", "name"],
        &["tag", "view", "v2"],
        &["tag", "view", "v1", "--json", "name,message"],
        &["tag", "view", "v1", "--json"],
        &["tag", "create", "v3"],
        &["tag", "create", "v3", "--jq", ".name"],
        &["tag", "delete", "v1", "--yes"],
        &["tag", "protect", "v*", "--add-allowed", "bob"],
        &["tag", "protect", "v*"],
        &["tag", "protect", "v*", "--json"],
        &["tag", "unprotect", "v*", "--yes"],
        &["tag", "protection", "list"],
        &["tag", "protection", "list", "--json", "name_pattern"],
        &["tag", "protection", "list", "--json"],
    ];
    insta::assert_snapshot!(t::output_report(runs, &fake, t::checkout));
}

/// Bug this prevents: `--add-allowed` taking somebody off the allow-list whom Forgejo keeps on it
/// and does not show, with nothing said.
#[test]
fn changing_an_allow_list_warns_about_the_names_forgejo_hides() {
    let said = |pattern: &str, allowed: &[&str]| {
        let argv = [&["tag", "protect", pattern], allowed].concat();
        let (result, said) = t::run_said(&argv, Arc::new(server()), t::checkout);
        result.unwrap();
        said
    };
    let hidden = "does not show the names on an allow-list";
    assert!(said("v*", &["--add-allowed", "bob"]).contains(hidden));
    assert!(!said("release-*", &["--add-allowed", "bob"]).contains(hidden), "a new rule");
    assert!(!said("v*", &[]).contains(hidden), "nothing is sent");
}

#[test]
fn somebody_forgejo_left_off_the_allow_list_is_named() {
    let argv = ["tag", "protect", "v*", "--add-allowed", "bob", "--add-allowed", "carol"];
    let (result, said) = t::run_said(&argv, Arc::new(server()), t::checkout);
    result.unwrap();
    assert!(said.contains("does not have carol; a user and a team need access"), "{said}");
    assert!(!said.contains("does not have bob"), "{said}");
}

/// Bug this prevents: "Created", exit 0, for one the server put on another commit.
#[test]
fn one_created_at_another_commit_than_asked_is_an_error() {
    let other = "0123456789abcdef0123456789abcdef01234567";
    let made = Canned::json(201, tag("v3", "").replace(SHA, other));
    let fake = server_from(t::on(t::transport(), "POST", "/api/v1/repos/o/r/tags", made));
    let (result, _) =
        t::run_captured(&["tag", "create", "v3", "--target", "main"], Arc::new(fake), t::checkout);
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 1, "{err}");
    let text = forgejo_core::error::render::render(&err, forgejo_core::error::render::Color::Never);
    assert!(text.contains(other) && text.contains(SHA), "{text}");
}
