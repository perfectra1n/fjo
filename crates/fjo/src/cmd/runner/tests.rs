//! `fjo runner`: scopes, names, and what each verb sends.

use std::sync::Arc;

use forgejo_core::http::FakeTransport;
use forgejo_core::http::transport::Canned;

use super::*;
use crate::cmd::support::testing::{self as t, on};

/// What a repository sees: its own runners, its owner's and the instance's. Runner 7 is named
/// `42`, runner 42 is not, and two share a name.
const RUNNERS: &str = r#"[
    {"id":1,"name":"own","status":"idle","repo_id":9,"owner_id":0,"labels":["docker"]},
    {"id":2,"name":"shared","status":"offline","repo_id":0,"owner_id":0},
    {"id":3,"name":"twin","status":"idle","repo_id":9},
    {"id":4,"name":"twin","status":"idle","repo_id":9},
    {"id":7,"name":"42","status":"idle","repo_id":9},
    {"id":42,"name":"other","status":"active","repo_id":9}]"#;

fn scope_routes(fake: FakeTransport, base: &str) -> FakeTransport {
    let one = r#"{"id":1,"name":"own","status":"idle","repo_id":9,"owner_id":4}"#;
    let made = r#"{"id":5,"uuid":"u-u","token":"made-1"}"#;
    let at = |path: &str| format!("{base}/runners{path}");
    let fake = on(fake, "GET", &at(""), t::one_page(RUNNERS));
    let fake = on(fake, "POST", &at(""), Canned::json(201, made));
    let fake = on(fake, "GET", &at("/1"), Canned::json(200, one));
    let fake = on(fake, "GET", &at("/99"), Canned::json(404, r#"{"message":"not found"}"#));
    let fake = on(fake, "DELETE", &at("/1"), t::empty());
    let fake = on(fake, "DELETE", &at("/42"), t::empty());
    on(fake, "GET", &at("/registration-token"), Canned::json(200, r#"{"token":"tok-123"}"#))
}

const REPO: &str = "/api/v1/repos/o/r/actions";

fn every_scope() -> Arc<FakeTransport> {
    let bases =
        [REPO, "/api/v1/orgs/acme/actions", "/api/v1/user/actions", "/api/v1/admin/actions"];
    Arc::new(bases.into_iter().fold(t::transport(), scope_routes))
}

fn fjo(argv: &[&str]) -> (Result<()>, String, Vec<String>) {
    let fake = every_scope();
    let (result, out) = t::run_captured(argv, Arc::clone(&fake), t::checkout);
    (result, out, t::requests(&fake))
}

/// Bug this prevents: a verb reaching another scope's route, so `--org` unregisters the
/// repository's runner, or the reverse.
#[test]
fn every_verb_addresses_the_scope_it_was_given() {
    for (flags, base) in [
        (&["-R", "o/r"][..], REPO),
        (&["--org", "acme"], "/api/v1/orgs/acme/actions"),
        (&["--user"], "/api/v1/user/actions"),
        (&["--admin"], "/api/v1/admin/actions"),
    ] {
        for (verb, request) in [
            (&["runner", "view", "id:1"][..], "GET /runners/1"),
            (&["runner", "create", "new"], "POST /runners"),
            (&["runner", "delete", "id:1", "--yes"], "DELETE /runners/1"),
            (&["runner", "token"], "GET /runners/registration-token"),
            (&["runner", "list"], "GET /runners"),
        ] {
            let argv = [verb, flags].concat();
            let (result, _, sent) = fjo(&argv);
            result.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            let want = request.replace(' ', &format!(" {base}"));
            assert!(sent.contains(&want), "{argv:?}: {sent:?}");
        }
    }
}

/// Bug this prevents: digits that are one runner's id and another's name unregistering whichever
/// was looked at first.
#[test]
fn a_runner_is_found_by_id_or_name_and_never_guessed() {
    for (typed, id) in
        [("own", 1), ("OWN", 1), ("1", 1), ("id:1", 1), ("name:42", 7), ("7", 7), ("shared", 2)]
    {
        let (result, out, _) = fjo(&["runner", "view", typed, "--jq", ".id"]);
        result.unwrap_or_else(|e| panic!("{typed}: {e}"));
        assert_eq!(out.trim(), id.to_string(), "{typed}");
    }
    let refused = |typed: &str, code: i32, said: &str| {
        let (result, _, _) = fjo(&["runner", "delete", typed, "--yes"]);
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), code, "{typed}: {e}");
        assert!(e.to_string().contains(said), "{typed}: {e}");
    };
    refused("42", 2, "pass `id:42` or `name:42`");
    refused("twin", 2, "(ids 3, 4)");
    refused("twin", 2, "runner view id:3");
    refused(
        "nobody",
        2,
        "has no runner named \"nobody\"; it has: 42, other, own, shared, twin, twin",
    );
    refused("99", 5, "");
}

/// Bug this prevents: `runner delete` of a runner the repository only borrows, which Forgejo
/// answers with a 404, reported as a runner that does not exist. Nothing is deleted, the others
/// named included.
#[test]
fn a_borrowed_runner_is_not_unregistered_here() {
    let (result, _, sent) = fjo(&["runner", "delete", "shared", "--yes"]);
    let e = result.unwrap_err();
    assert!(e.to_string().contains("registered at the instance"), "{e}");
    let (result, _, both) = fjo(&["runner", "delete", "own", "shared", "--yes"]);
    result.unwrap_err();
    assert!(!sent.iter().chain(&both).any(|r| r.starts_with("DELETE")), "{sent:?} {both:?}");
    // An administrator unregisters any of them.
    for argv in [
        &["runner", "delete", "own", "--admin", "--yes"][..],
        &["admin", "runner", "delete", "own", "--yes"],
    ] {
        let (result, _, sent) = fjo(argv);
        result.unwrap();
        assert!(sent.contains(&"DELETE /api/v1/admin/actions/runners/1".to_owned()), "{sent:?}");
    }
}

/// `$(fjo runner token)` is the token and nothing else, and `create` prints what the process needs.
#[test]
fn tokens_are_printed_whole() {
    assert_eq!(fjo(&["runner", "token"]).1, "tok-123\n");
    let (result, out, _) = fjo(&["runner", "create", "new", "--jq", ".uuid + \" \" + .token"]);
    result.unwrap();
    assert_eq!(out.trim(), "u-u made-1");
    let (_, out, _) = fjo(&["runner", "create", "new"]);
    assert!(out.contains("made-1"), "{out}");
}

#[test]
fn create_sends_what_was_asked() {
    let fake = every_scope();
    let argv = ["runner", "create", "new", "-d", "builds docs", "--ephemeral"];
    t::run_captured(&argv, Arc::clone(&fake), t::checkout).0.unwrap();
    let sent = t::calls(&fake, "POST", &format!("{REPO}/runners"));
    let sent: serde_json::Value =
        serde_json::from_slice(sent[0].body.as_deref().unwrap_or_default()).unwrap();
    assert_eq!(
        sent,
        serde_json::json!({"name":"new","description":"builds docs","ephemeral":true})
    );
}

/// Bug this prevents: `run runners --admin`, which says it lists every runner on the instance,
/// listing only those of no repository or account: Forgejo does that unless told `visible=true`.
#[test]
fn run_runners_prints_what_runner_list_does_with_borrowed_runners() {
    for (flags, base) in [(&[][..], REPO), (&["--admin"], "/api/v1/admin/actions")] {
        let fake = every_scope();
        let print = |verb: &[&str]| {
            let argv = [verb, flags].concat();
            let (result, out) = t::run_captured(&argv, Arc::clone(&fake), t::checkout);
            result.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            out
        };
        assert_eq!(print(&["run", "runners"]), print(&["runner", "list"]));
        let call = &t::calls(&fake, "GET", &format!("{base}/runners"))[0];
        assert_eq!(call.query_param("visible"), Some("true"));
    }
    let (_, out, _) = fjo(&["runner", "list", "--status", "OFFLINE", "--jq", ".[].name"]);
    assert_eq!(out.trim(), "shared");
}

#[test]
fn a_runner_reference_is_an_id_or_a_name() {
    let parse = |s: &str| s.parse::<RunnerRef>();
    let digits = |id, typed: &str| RunnerRef::Digits { id, typed: typed.to_owned() };
    assert_eq!(parse("12").unwrap(), digits(12, "12"));
    assert_eq!(parse("007").unwrap(), digits(7, "007"));
    assert_eq!(parse("+7").unwrap(), RunnerRef::Name("+7".into()));
    assert_eq!(
        parse("99999999999999999999").unwrap(),
        RunnerRef::Name("99999999999999999999".into())
    );
    assert_eq!(parse("id:12").unwrap(), RunnerRef::Id(12));
    assert_eq!(parse("name:12").unwrap(), RunnerRef::Name("12".into()));
    for bad in ["", "id:", "id:x", "id:+7", "name:", "  "] {
        assert!(parse(bad).is_err(), "{bad:?}");
    }
}
