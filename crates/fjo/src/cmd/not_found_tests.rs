//! What each command says when the server answers 404 for what it was asked about: the object the
//! user named, never a word of the API's path, and never that the instance lacks an endpoint it has.

use std::sync::Arc;

use forgejo_core::Error;
use forgejo_core::http::transport::Canned;

use crate::cmd::support::testing;

/// The failure of `argv` when `method path` answers 404. The repository `o/r` is there.
fn refused(argv: &[&str], method: &str, path: &str) -> Error {
    let missing = r#"{"message":"The target couldn't be found."}"#;
    let repo = r#"{"id":1,"name":"r","full_name":"o/r","default_branch":"main"}"#;
    let mut fake = testing::on(
        testing::transport(),
        method,
        &format!("/api/v1/{path}"),
        Canned::json(404, missing),
    );
    fake = testing::on(fake, "GET", "/api/v1/repos/o/r", Canned::json(200, repo));
    crate::runtime::testing::probe_404();
    testing::run_argv(argv, Arc::new(fake), testing::checkout).expect_err("a 404")
}

#[test]
fn a_404_names_what_the_user_asked_for() {
    for (argv, method, path, want) in [
        (
            &["mirror", "delete", "nope", "--yes", "-R", "o/r"][..],
            "DELETE",
            "repos/o/r/push_mirrors/nope",
            "there is no push mirror nope",
        ),
        (&["package", "list", "nope"], "GET", "packages/nope", {
            "there is no user or organization nope"
        }),
        (
            &["wiki", "view", "Release Process", "-R", "o/r"],
            "GET",
            "repos/o/r/wiki/page/Release-Process",
            "there is no wiki page \"Release Process\"",
        ),
        (&["wiki", "list", "-R", "o/r"], "GET", "repos/o/r/wiki/pages", "there is no wiki o/r"),
        (&["user", "view", "nope"], "GET", "users/nope", "there is no user nope"),
        (&["org", "view", "nope"], "GET", "orgs/nope", "there is no organization nope"),
        (&["org", "member", "list", "nope"], "GET", "orgs/nope/members", {
            "there is no organization nope"
        }),
        (&["team", "list", "nope"], "GET", "orgs/nope/teams", "there is no organization nope"),
        (&["notification", "pin", "9"], "PATCH", "notifications/threads/9", {
            "there is no notification 9"
        }),
        (
            &["admin", "org", "create", "acme", "--owner", "nope"],
            "POST",
            "admin/users/nope/orgs",
            "there is no user nope",
        ),
        (
            &["quota", "rules", "view", "nope"],
            "GET",
            "admin/quota/rules/nope",
            "there is no quota rule nope",
        ),
        (
            &["quota", "status", "--user", "nope"],
            "GET",
            "admin/users/nope/quota",
            "there is no user nope",
        ),
    ] {
        let e = refused(argv, method, path);
        assert_eq!(e.to_string(), format!("{want} (HTTP 404)"), "{argv:?}");
        assert_eq!(e.exit_code(), 5, "{argv:?}");
    }
}

/// Bug this prevents: `admin quota` leaving out that quotas are off by default, which `quota` says
/// of the same endpoints; and a rule blamed when it is its group that is not there.
#[test]
fn a_quota_404_names_the_rule_the_group_and_the_switch() {
    let rules = "admin/quota/groups/basic/rules/small";
    for (argv, method, path, named) in [
        (&["quota", "rules", "view", "small"][..], "GET", "admin/quota/rules/small", "rule small"),
        (&["quota", "groups", "add-rule", "basic", "small"], "PUT", rules, "group basic"),
        (&["admin", "quota", "group", "add-rule", "basic", "small"], "PUT", rules, "group basic"),
        (
            &["admin", "quota", "group", "users", "basic"],
            "GET",
            "admin/quota/groups/basic/users",
            "group basic",
        ),
        (
            &["admin", "quota", "rule", "delete", "small", "--yes"],
            "DELETE",
            "admin/quota/rules/small",
            "rule small",
        ),
    ] {
        let e = refused(argv, method, path);
        let hint = e.ctx.hint.clone().unwrap_or_default();
        assert!(hint.contains("[quota] ENABLED = true"), "{argv:?}: {hint}");
        assert!(hint.contains(named), "{argv:?}: {hint}");
    }
}
