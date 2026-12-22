use std::sync::Arc;

use forgejo_core::context::git::FakeGit;
use forgejo_core::http::FakeTransport;
use forgejo_core::http::transport::Canned;

use super::*;
use crate::cmd::support::testing as t;

const RENAME: &str = "/api/v1/orgs/acme/rename";

fn acme(reply: Canned) -> Arc<FakeTransport> {
    let org = |name: &str| Canned::json(200, format!(r#"{{"id":3,"username":"{name}"}}"#));
    let fake = t::on(t::transport(), "GET", "/api/v1/orgs/acme", org("acme"));
    // What a former name leads to.
    let fake = t::on(fake, "GET", "/api/v1/orgs/before", org("acme"));
    let fake = t::on_fn(fake, "GET", "/api/v1/users/acme/repos", |_| {
        Canned::json(200, r#"[{"id":1}]"#).with_header("x-total-count", "3")
    });
    Arc::new(t::on(fake, "POST", RENAME, reply))
}

fn rename(from: &str, to: &str, git: fn() -> FakeGit) -> (t::Said, Arc<FakeTransport>) {
    let fake = acme(t::empty());
    (t::run_both(&["org", "rename", from, to, "--yes"], &fake, git), fake)
}

fn nowhere() -> FakeGit {
    FakeGit::not_a_repo()
}

/// The organization is renamed under the name the server has for it, whichever was typed.
#[test]
fn an_organization_is_renamed_by_the_name_the_server_has() {
    for typed in ["acme", "before"] {
        let (said, fake) = rename(typed, "corp", nowhere);
        said.result.unwrap();
        assert_eq!(said.out, "");
        assert_eq!(
            t::requests(&fake),
            [format!("GET /api/v1/orgs/{typed}"), format!("POST {RENAME}")]
        );
        assert_eq!(t::body(&fake, "POST", RENAME), serde_json::json!({"new_name": "corp"}));
    }
}

/// Bug this prevents: Forgejo's success for a rename to the present name reported as a rename.
#[test]
fn the_name_it_has_is_refused_before_the_rename() {
    for typed in ["acme", "before"] {
        let (said, fake) = rename(typed, "acme", nowhere);
        let e = said.result.unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(t::calls(&fake, "POST", RENAME).is_empty());
    }
}

#[test]
fn the_question_counts_the_repositories_and_no_answer_renames_nothing() {
    let fake = acme(t::empty());
    let argv = ["org", "rename", "acme", "corp"];
    let e = t::run_captured(&argv, Arc::clone(&fake), nowhere).0.unwrap_err();
    let said = e.to_string();
    assert!(said.contains("acme to corp") && said.contains("its 3 repositories"), "{said}");
    assert!(t::calls(&fake, "POST", RENAME).is_empty());
}

#[test]
fn only_a_bare_500_is_explained_by_the_cooldown() {
    for (status, explained) in [(500, true), (422, false), (403, false), (502, false)] {
        let fake = acme(Canned::json(status, r#"{"message":"no"}"#));
        let argv = ["org", "rename", "acme", "corp", "--yes"];
        let e = t::run_captured(&argv, fake, nowhere).0.unwrap_err();
        let hint = e.ctx.hint.unwrap_or_default();
        assert_eq!(hint.contains("USERNAME_COOLDOWN_PERIOD"), explained, "{status}: {hint}");
    }
}

fn checkout() -> FakeGit {
    FakeGit::repo()
        .with_remote("origin", "https://forge.test/Acme/r.git")
        .with_remote("fork", "https://forge.test/me/r.git")
        .with_remote("hub", "git@github.com:acme/r.git")
        .with_remote("other", "https://github.com/acme/r.git")
        .with_remote("secret", "https://ada:hunter2@forge.test/acme/r.git")
        .with_config("remote.origin.fjo-resolved", "acme/r")
}

/// Bug this prevents: a checkout whose remotes and saved default stop working, or lead to a
/// stranger who takes the old name, with nothing said; and a password in a remote printed.
#[test]
fn what_still_names_the_old_organization_in_the_checkout_is_said() {
    let (said, _) = rename("acme", "corp", checkout);
    said.result.unwrap();
    insta::assert_snapshot!(said.err);
    assert!(!said.err.contains("hunter2"), "{}", said.err);
    t::assert_pasteable(&said.err);
}

/// A checkout of something else, and a rename that changes only the case, which every address
/// ignores, have nothing to change.
#[test]
fn nothing_is_said_where_nothing_names_the_old_one() {
    for (to, git) in
        [("corp", t::checkout as fn() -> FakeGit), ("corp", nowhere), ("ACME", checkout)]
    {
        let (said, _) = rename("acme", to, git);
        said.result.unwrap();
        assert_eq!(said.err, "", "{to}");
    }
}

#[test]
fn an_address_keeps_everything_but_its_owner() {
    for (url, to) in [
        ("https://h/Acme/r.git", Some("https://h/corp/r.git")),
        ("https://h/acme/acme/acme", Some("https://h/acme/corp/acme")),
        ("ssh://git@h:22/acme/r", Some("ssh://git@h:22/corp/r")),
        ("git@h:acme/r.git", Some("git@h:corp/r.git")),
        ("https://h/other/acme", None),
        ("acme", None),
    ] {
        assert_eq!(moved(url, "acme", "corp").as_deref(), to, "{url}");
    }
}

#[test]
fn the_report_promises_a_redirect_only_where_forgejo_makes_one() {
    assert_eq!(done("acme", "Acme"), "renamed acme to Acme");
    assert!(done("acme", "corp").contains("until somebody else takes that name"));
}

/// Separate addresses to fetch and to push are changed separately, and several to push are left
/// to the user.
#[test]
fn a_push_address_of_its_own_is_changed_as_one() {
    let host = Instance::alone("h.test").unwrap();
    let remote = |push: &[&str]| Remote {
        name: "origin".to_owned(),
        fetch: Some("https://h.test/up/r".to_owned()),
        push: push.iter().map(|url| (*url).to_owned()).collect(),
    };
    let one = addresses(&host, &remote(&["https://h.test/acme/r"]), "acme", "corp");
    assert_eq!(
        one,
        ["remote origin still names acme; `git remote set-url --push origin \
          https://h.test/corp/r` changes it"]
    );
    let ssh = addresses(&host, &remote(&["ssh://git@h.test:22/acme/r"]), "acme", "corp");
    assert!(ssh[0].contains(" ssh://git@h.test:22/corp/r`"), "{ssh:?}");
    let two = ["https://h.test/acme/r", "https://h.test/up/r"];
    let two = addresses(&host, &remote(&two), "acme", "corp");
    assert_eq!(two.len(), 1);
    assert!(two[0].contains("change acme to corp in its address"), "{two:?}");
}
