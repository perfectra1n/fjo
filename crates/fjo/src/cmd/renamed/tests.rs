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

/// Bug this prevents: an organization that a token may rename and whose repositories it may not
/// list, not renamed because the question could not count them.
#[test]
fn the_question_is_asked_without_the_count_where_the_token_may_not_have_it() {
    let refused =
        r#"{"message":"token does not have at least one of required scope(s): [read:repository]"}"#;
    let org = Canned::json(200, r#"{"id":3,"username":"acme"}"#);
    let fake = t::on(t::transport(), "GET", "/api/v1/orgs/acme", org);
    let fake = Arc::new(t::on(fake, "GET", "/api/v1/users/acme/repos", Canned::json(403, refused)));
    let e = t::run_captured(&["org", "rename", "acme", "corp"], fake, nowhere).0.unwrap_err();
    assert_eq!(e.exit_code(), 2, "{e}");
    assert!(e.to_string().contains("acme to corp; its repositories move to corp/"), "{e}");
}

/// Bug this prevents: the cooldown given as the cause where the server said another, and as a
/// cause at all for an administrator's rename, which it does not stop.
#[test]
fn only_a_500_without_a_reason_is_explained_by_the_cooldown() {
    for (status, reason, explained) in [
        (500, "", true),
        (500, "rename user directory: permission denied", false),
        (422, "", false),
        (502, "", false),
    ] {
        let body = format!(r#"{{"message":"{reason}"}}"#);
        let argv = ["org", "rename", "acme", "corp", "--yes"];
        let e = t::run_captured(&argv, acme(Canned::json(status, &*body)), nowhere).0.unwrap_err();
        let hint = e.ctx.hint.unwrap_or_default();
        assert_eq!(hint.contains("USERNAME_COOLDOWN_PERIOD"), explained, "{status}: {hint}");

        let ada = Canned::json(200, r#"{"id":5,"login":"ada"}"#);
        let fake = t::on(t::transport(), "GET", "/api/v1/users/ada", ada);
        let post = "/api/v1/admin/users/ada/rename";
        let fake = Arc::new(t::on(fake, "POST", post, Canned::json(status, body)));
        let argv = ["admin", "user", "rename", "ada", "bea", "--yes"];
        let e = t::run_captured(&argv, fake, nowhere).0.unwrap_err();
        assert!(!format!("{e:?}").contains("COOLDOWN"), "{e:?}");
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
fn the_report_names_the_remotes_only_where_there_is_something_to_change() {
    assert_eq!(done("acme", "Acme"), "renamed acme to Acme");
    assert!(done("acme", "corp").contains("change every remote that names acme"));
}

/// A repository with `remotes` as its `.git/config` has them.
fn configured(remotes: &str) -> (tempfile::TempDir, forgejo_core::context::GitCli) {
    let dir = tempfile::tempdir().unwrap();
    t::git_in(dir.path(), &["init", "-q"]);
    let config = dir.path().join(".git/config");
    let had = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, format!("{had}{remotes}")).unwrap();
    let git = forgejo_core::context::GitCli::in_dir(dir.path());
    (dir, git)
}

/// Bug this prevents: `git remote set-url` with one address where the remote has several, which
/// changes another one than was meant, and `--push` for addresses to push to that come from
/// `url`, which adds a `pushurl` beside them. The printed commands are run, and nothing but the
/// owner of each address may have changed.
#[test]
fn the_printed_commands_change_every_address_and_nothing_else() {
    let host = Instance::alone("h.test").unwrap();
    let config = r#"
[url "https://h.test/"]
    insteadOf = short:
[remote "both"]
    url = https://h.test/acme/r.git
    url = https://hxtest/acme/r.git
    url = ssh://git@h.test:22/Acme/r+(1).git
    url = https://h.test/up/r.git
[remote "pushes"]
    url = https://h.test/acme/r.git
    pushurl = https://h.test/acme/r.git
    pushurl = https://h.test/acme/r
    pushurl = https://h.test/up/r.git
[remote "one"]
    url = https://h.test/up/r.git
    pushurl = git@h.test:acme/r.git
[remote "plain"]
    url = https://h.test/acme/r.git
[remote "short"]
    url = short:acme/r.git
"#;
    let (dir, git) = configured(config);
    let lines = remotes_left(&host, &git, "acme", "corp").unwrap();
    assert_eq!(lines.len(), 8, "{lines:#?}");
    for line in &lines {
        let command = line.split('`').nth(1).unwrap();
        let words = t::shell_words(command);
        // `git -C DIR` for the directory the command was run in, which is not the scratch one.
        let at = words.iter().position(|w| w == "remote").unwrap();
        t::git_in(dir.path(), &words[at..].iter().map(String::as_str).collect::<Vec<_>>());
    }
    let now = std::fs::read_to_string(dir.path().join(".git/config")).unwrap();
    let list = |text: &str| -> Vec<String> {
        let urls = text.lines().map(str::trim);
        urls.filter(|l| l.contains("url = ") || l.starts_with('[')).map(str::to_owned).collect()
    };
    let after = config
        .replace("h.test/acme/", "h.test/corp/")
        .replace("22/Acme/", "22/corp/")
        .replace(":acme/", ":corp/");
    let now = now[now.find("[url").unwrap()..].to_owned();
    assert_eq!(list(&now), list(&after));
    assert!(remotes_left(&host, &git, "acme", "corp").unwrap().is_empty());
}

/// Bug this prevents: `git remote set-url hub git@github.com:corp/r.git` offered for a mirror on
/// GitHub, whose owner nobody renamed. An alias or a name of the instance's own domain may be it.
#[test]
fn a_command_is_offered_only_for_a_host_that_may_be_the_instance() {
    for (ssh, host, may) in [
        ("forge", "git.example.org", true),
        ("ssh.example.org", "git.example.org", true),
        ("ssh.git.example.org", "git.example.org", true),
        ("example.org", "git.example.org", true),
        ("github.com", "git.example.org", false),
        ("github.com", "codeberg.org", false),
        ("github.com", "gitea.com", false),
        ("notexample.org", "git.example.org", false),
        ("10.0.0.2", "10.0.0.1", false),
        ("10.0.0.2", "git.example.org", false),
    ] {
        assert_eq!(may_be(ssh, host), may, "{ssh} {host}");
    }
    let host = Instance::alone("git.example.org").unwrap();
    let at = |url: &str| {
        let git = FakeGit::repo().with_remote("hub", url);
        remotes_left(&host, &git, "acme", "corp").unwrap().join("\n")
    };
    assert!(at("forge:acme/r").contains("`git remote set-url hub forge:corp/r` changes it"));
    let hub = at("git@github.com:acme/r.git");
    assert!(hub.contains("names acme too, at github.com") && !hub.contains('`'), "{hub}");
    assert_eq!(at("https://github.com/acme/r.git"), "");
}

/// Bug this prevents: the password in one of several addresses printed as part of the expression
/// that finds it.
#[test]
fn an_address_with_a_password_is_left_to_the_user() {
    let host = Instance::alone("h.test").unwrap();
    let push = ["https://ada:hunter2@h.test/acme/r", "https://h.test/up/r"];
    let git = FakeGit::repo().with_push_urls("origin", "https://h.test/up/r", &push);
    let lines = remotes_left(&host, &git, "acme", "corp").unwrap();
    assert_eq!(lines.len(), 1);
    assert!(!lines[0].contains("hunter2"), "{lines:?}");
    assert!(lines[0].contains("`git remote set-url --push origin NEW-URL OLD-URL`"), "{lines:?}");
}
