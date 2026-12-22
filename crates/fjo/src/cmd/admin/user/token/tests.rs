use std::sync::Arc;

use forgejo_core::http::FakeTransport;
use forgejo_core::http::transport::Canned;

use crate::cmd::support::testing as t;

const AT: &str = "/api/v1/admin/users/bot/tokens";
const VALUE: &str = "0123456789abcdef0123456789abcdef01234567";
/// A token named like another one's id, and two that differ only in case.
const TOKENS: &str = r#"[
    {"id":7,"name":"42","scopes":["read:user"],"token_last_eight":"aaaaaaaa"},
    {"id":42,"name":"deploy","scopes":["all"],"token_last_eight":"bbbbbbbb"},
    {"id":43,"name":"Deploy","scopes":["all"],"token_last_eight":"cccccccc"}]"#;

/// The account, under its login and under the one it had.
fn accounts() -> FakeTransport {
    ["bot", "robot"].iter().fold(t::transport(), |fake, name| {
        let bot = Canned::json(200, r#"{"id":5,"login":"bot"}"#);
        t::on(fake, "GET", &format!("/api/v1/users/{name}"), bot)
    })
}

fn server() -> Arc<FakeTransport> {
    let fake = t::on(accounts(), "GET", AT, t::one_page(TOKENS));
    let made = format!(r#"{{"id":9,"name":"ci","scopes":["write:issue"],"sha1":"{VALUE}"}}"#);
    let fake = t::on(fake, "POST", AT, Canned::json(201, &made));
    let ids = ["7", "42", "43"];
    Arc::new(ids.iter().fold(fake, |f, id| t::on(f, "DELETE", &format!("{AT}/{id}"), t::empty())))
}

fn token(words: &[&str], fake: &Arc<FakeTransport>) -> t::Said {
    t::run_both(&[&["admin", "user", "token"], words].concat(), fake, t::checkout)
}

/// Bug this prevents: the token named `42` asked for and the token whose id is 42 deleted, which
/// is what Forgejo makes of the name.
#[test]
fn a_token_is_deleted_by_its_exact_name_or_by_an_id_that_is_said_to_be_one() {
    for (words, ids) in [
        (&["42"][..], &["7"][..]),
        (&["--id", "42"], &["42"]),
        (&["deploy"], &["42"]),
        (&["Deploy", "--id", "43", "--id", "7"], &["43", "7"]),
    ] {
        let fake = server();
        token(&[&["delete", "bot", "--yes"], words].concat(), &fake).result.unwrap();
        let deleted: Vec<String> =
            t::requests(&fake).into_iter().filter(|r| r.starts_with("DELETE")).collect();
        let expected: Vec<String> = ids.iter().map(|id| format!("DELETE {AT}/{id}")).collect();
        assert_eq!(deleted, expected, "{words:?}");
    }
}

#[test]
fn a_token_that_is_not_there_deletes_nothing() {
    for (words, says) in [
        (&["DEPLOY"][..], "did you mean \"Deploy\" or \"deploy\"?"),
        (&["deploy", "nope"], "has no access token named \"nope\""),
        (&["--id", "8"], "no access token with the id 8; `fjo admin user token list bot"),
    ] {
        let fake = server();
        let e = token(&[&["delete", "bot", "--yes"], words].concat(), &fake).result.unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        let said =
            forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
        let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(said.contains(says), "{said}");
        assert!(!t::requests(&fake).iter().any(|r| r.starts_with("DELETE")), "{words:?}");
    }
    let e = token(&["delete", "bot", "deploy"], &server()).result.unwrap_err();
    assert!(e.to_string().contains("--yes"), "{e}");
}

/// The value is on stdout, once, and nowhere else.
#[test]
fn a_created_token_is_printed_once_and_only_on_stdout() {
    let fake = server();
    let create = ["create", "bot", "ci", "--scope", "write:issue", "--scope", "read:user"];
    let said = token(&create, &fake);
    said.result.unwrap();
    assert_eq!(said.out.matches(VALUE).count(), 1, "{}", said.out);
    assert!(!said.err.contains(VALUE), "{}", said.err);
    assert_eq!(
        t::body(&fake, "POST", AT),
        serde_json::json!({"name": "ci", "scopes": ["write:issue", "read:user"]})
    );
    let said = token(&[&create[..], &["--jq", ".sha1"]].concat(), &server());
    assert_eq!(said.out, format!("{VALUE}\n"));
}

/// Bug this prevents: a former login, which every other command follows to the account, refused
/// here because what creates a token follows no redirect. A token that may not read accounts
/// still creates one, for the login as typed.
#[test]
fn a_former_login_is_the_account_it_leads_to() {
    let words = ["ci", "--scope", "all", "--jq", ".sha1"];
    let fake = server();
    let said = token(&[&["create", "robot"], &words[..]].concat(), &fake);
    said.result.unwrap();
    assert_eq!(t::calls(&fake, "POST", AT).len(), 1);

    let refused = Canned::json(
        403,
        r#"{"message":"token does not have at least one of required scope(s): [read:user]"}"#,
    );
    let made = Canned::json(201, format!(r#"{{"id":9,"name":"ci","sha1":"{VALUE}"}}"#));
    let fake = t::on(t::transport(), "GET", "/api/v1/users/bot", refused);
    let fake = Arc::new(t::on(fake, "POST", AT, made));
    let said = token(&[&["create", "bot"], &words[..]].concat(), &fake);
    said.result.unwrap();
    assert_eq!(said.out, format!("{VALUE}\n"));
}

/// Bug this prevents: "save this token now" about a value that was printed nowhere.
#[test]
fn a_value_that_is_not_in_the_output_is_said_to_be_lost() {
    let create = ["create", "bot", "ci", "--scope", "all"];
    for (output, lost) in [
        (&["--json", "id,name"][..], true),
        (&["--jq", ".id"], true),
        (&["--json", "id,name", "--template", "{{.id}}"], true),
        (&["--json", "id,sha1"], false),
        (&["--jq", "."], false),
        (&[], false),
    ] {
        let said = token(&[&create[..], output].concat(), &server());
        said.result.unwrap();
        assert_eq!(said.out.contains(VALUE), !lost, "{output:?}");
        assert!(!said.err.contains(VALUE), "{}", said.err);
        let named = said.err.contains("`fjo admin user token delete bot --host forge.test --id 9`");
        assert_eq!(named, lost, "{output:?}: {}", said.err);
    }
}

/// Bug this prevents: an answer that broke off read as a failure, and the token it made left on
/// the account with nobody told.
#[test]
fn a_token_that_may_have_been_made_is_named_with_the_command_that_deletes_it() {
    for answer in [
        Canned::lost(),
        Canned::json(201, r#"{"id":9,"name":"ci","sha1":""}"#),
        Canned::json(201, format!(r#"{{"id":9,"name":"ci","sha1":"{VALUE}""#)),
    ] {
        let fake = Arc::new(t::on(accounts(), "POST", AT, answer));
        let said = token(&["create", "bot", "ci", "--scope", "all"], &fake);
        let e = said.result.unwrap_err();
        let text =
            forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
        assert!(!format!("{text}{e:?}{}{}", said.out, said.err).contains(VALUE), "{text}");
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(text.contains("fjo admin user token delete bot ci --host"), "{text}");
    }
}

/// Forgejo refuses a token without a scope; that is known before anything is sent.
#[test]
fn a_token_needs_a_scope() {
    let argv = ["fjo", "admin", "user", "token", "create", "bot", "ci"];
    let e = crate::cli::command().try_get_matches_from(argv).unwrap_err();
    assert!(e.to_string().contains("--scope"), "{e}");
}

#[test]
fn the_list_shows_names_ids_and_scopes() {
    insta::assert_snapshot!(token(&["list", "bot"], &server()).out);
}
