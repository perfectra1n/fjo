//! The engine against the test seam's instance: what a TAB offers, what it asks the instance,
//! and what each shell's script is handed.

use std::ffi::OsString;
use std::sync::Arc;

use forgejo_core::http::transport::{Canned, FakeTransport};

use super::*;
use crate::cmd::support::testing as t;
use crate::runtime::testing as seam;

fn words(w: &[&str]) -> Vec<OsString> {
    w.iter().map(OsString::from).collect()
}

/// Complete the last word of `line` for `shell`, against `fake`, in a checkout of `o/r` on the
/// seam's instance. Returns the candidates' values and helps.
fn tab_with(
    shell: Shell,
    line: &[&str],
    fake: &Arc<FakeTransport>,
    git: fn() -> forgejo_core::context::git::FakeGit,
) -> Vec<(String, String)> {
    seam::install(seam::Seam { transport: fake.clone(), git });
    let found = complete(shell, words(line), line.len() - 1, None);
    seam::clear();
    crate::session::begin(&crate::global::GlobalOpts::default());
    found
        .iter()
        .map(|c| {
            let help = c.get_help().map(ToString::to_string).unwrap_or_default();
            (c.get_value().to_string_lossy().into_owned(), help)
        })
        .collect()
}

fn tab(line: &[&str], fake: &Arc<FakeTransport>) -> Vec<String> {
    tab_with(Shell::Fish, line, fake, t::checkout).into_iter().map(|(v, _)| v).collect()
}

/// A transport that answers nothing: proof a completion sent nothing it should not have.
fn silent() -> Arc<FakeTransport> {
    Arc::new(t::transport())
}

const ISSUES: &str =
    r#"[{"number":7,"title":"Fix the widget"},{"number":12,"title":"Crash on start"}]"#;

#[test]
fn completing_top_level_lists_groups_but_not_the_hidden_tea_aliases() {
    let found = tab(&["fjo", ""], &silent());
    for group in ["pr", "issue", "doctor", "raw", "api"] {
        assert!(found.iter().any(|f| f == group), "{group} missing: {found:?}");
    }
    for (hidden, _) in crate::cmd::alias::BUILTIN {
        assert!(!found.iter().any(|f| f == hidden), "{hidden} offered: {found:?}");
    }
}

#[test]
fn raw_group_completes_its_operations_lazily() {
    let found = tab(&["fjo", "raw", "repo", "create-pull"], &silent());
    assert!(found.contains(&"create-pull-request".to_owned()), "{found:?}");
    assert!(found.iter().all(|f| f.starts_with("create-pull")), "{found:?}");
}

#[test]
fn raw_leaf_flags_complete() {
    let found = tab(&["fjo", "raw", "repo", "create-pull-request", "--he"], &silent());
    assert!(found.contains(&"--head".to_owned()), "{found:?}");
    let found = tab(&["fjo", "raw", "repo", "create-pull-request", "--js"], &silent());
    assert!(found.contains(&"--json".to_owned()), "the globals reach raw leaves too: {found:?}");
}

#[test]
fn issue_numbers_complete_with_titles() {
    let fake = Arc::new(t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/issues",
        Canned::json(200, ISSUES),
    ));
    let found = tab_with(Shell::Fish, &["fjo", "issue", "view", ""], &fake, t::checkout);
    assert!(found.contains(&("7".to_owned(), "Fix the widget".to_owned())), "{found:?}");
    let calls = t::calls(&fake, "GET", "/api/v1/repos/o/r/issues");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].query_param("state"), Some("all"), "view works on a closed issue too");
    assert_eq!(calls[0].query_param("limit"), Some("50"));
    // A prefix narrows them.
    let found = tab(&["fjo", "issue", "view", "1"], &fake);
    assert_eq!(found, ["12"]);
}

/// Bug this prevents: `issue reopen <TAB>` offering only open issues, none of which it can reopen.
#[test]
fn each_command_lists_the_state_it_acts_on() {
    let fake = Arc::new(t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/issues",
        Canned::json(200, ISSUES),
    ));
    let fake_pr =
        Arc::new(t::on(t::transport(), "GET", "/api/v1/repos/o/r/pulls", Canned::json(200, "[]")));
    let fake_ms = Arc::new(t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/milestones",
        Canned::json(200, "[]"),
    ));
    let state = |fake: &Arc<FakeTransport>, line: &[&str], path: &str| -> String {
        let before = t::calls(fake, "GET", path).len();
        tab(line, fake);
        let calls = t::calls(fake, "GET", path);
        assert_eq!(calls.len(), before + 1, "{line:?}");
        calls.last().and_then(|c| c.query_param("state")).unwrap_or_default().to_owned()
    };
    assert_eq!(state(&fake, &["fjo", "issue", "reopen", ""], "/api/v1/repos/o/r/issues"), "closed");
    assert_eq!(state(&fake, &["fjo", "issue", "close", ""], "/api/v1/repos/o/r/issues"), "open");
    assert_eq!(state(&fake, &["fjo", "issue", "comment", ""], "/api/v1/repos/o/r/issues"), "all");
    assert_eq!(state(&fake_pr, &["fjo", "pr", "reopen", ""], "/api/v1/repos/o/r/pulls"), "closed");
    assert_eq!(state(&fake_pr, &["fjo", "pr", "merge", ""], "/api/v1/repos/o/r/pulls"), "open");
    assert_eq!(
        state(&fake_ms, &["fjo", "milestone", "reopen", ""], "/api/v1/repos/o/r/milestones"),
        "closed"
    );
}

#[test]
fn numbers_already_on_the_line_are_not_offered_again() {
    let fake = Arc::new(t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/issues",
        Canned::json(200, ISSUES),
    ));
    let found = tab(&["fjo", "issue", "close", "7", ""], &fake);
    assert!(found.contains(&"12".to_owned()) && !found.contains(&"7".to_owned()), "{found:?}");
}

#[test]
fn labels_come_from_the_repository_or_the_org_the_line_names() {
    let fake = t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/labels",
        Canned::json(200, r#"[{"name":"kind/bug","description":"a bug"}]"#),
    );
    let fake = Arc::new(t::on(
        fake,
        "GET",
        "/api/v1/orgs/acme/labels",
        Canned::json(200, r#"[{"name":"org-wide","description":""}]"#),
    ));
    assert_eq!(tab(&["fjo", "issue", "edit", "7", "--add-label", ""], &fake), ["kind/bug"]);
    // No guess at whether the owner is an organization: only the repository was asked.
    assert!(fake.calls().iter().all(|c| !c.path.contains("/orgs/")), "{:?}", fake.calls());
    let values: Vec<String> = tab(&["fjo", "label", "edit", "--org", "acme", ""], &fake)
        .into_iter()
        .filter(|v| !v.starts_with('-'))
        .collect();
    assert_eq!(values, ["org-wide"]);
}

/// Secrets and variables come from the scope the line names, and never the repository's in its
/// place.
#[test]
fn secrets_and_variables_respect_org_and_user() {
    let fake = t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/actions/secrets",
        Canned::json(200, r#"[{"name":"REPO_S"}]"#),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/orgs/acme/actions/secrets",
        Canned::json(200, r#"[{"name":"ORG_S"}]"#),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/user/actions/secrets",
        Canned::json(200, r#"[{"name":"USER_S"}]"#),
    );
    let fake = Arc::new(t::on(
        fake,
        "GET",
        "/api/v1/user/actions/variables",
        Canned::json(200, r#"[{"name":"USER_V"}]"#),
    ));
    let values = |line: &[&str]| -> Vec<String> {
        tab(line, &fake).into_iter().filter(|v| !v.starts_with('-')).collect()
    };
    assert_eq!(values(&["fjo", "secret", "delete", ""]), ["REPO_S"]);
    assert_eq!(values(&["fjo", "secret", "delete", "--org", "acme", ""]), ["ORG_S"]);
    assert_eq!(values(&["fjo", "secret", "delete", "--user", ""]), ["USER_S"]);
    assert_eq!(values(&["fjo", "variable", "delete", "--user", ""]), ["USER_V"]);
}

#[test]
fn fields_complete_after_the_last_comma_and_skip_given_ones() {
    let found = tab(&["fjo", "issue", "list", "--json", "number,tit"], &silent());
    assert_eq!(found, ["number,title"]);
    let found = tab(&["fjo", "issue", "list", "--json", "number,"], &silent());
    assert!(found.contains(&"number,title".to_owned()), "{found:?}");
    assert!(!found.contains(&"number,number".to_owned()), "{found:?}");
}

const TEAMS: &str = r#"[{"name":"core","description":"","organization":{"username":"acme"}}]"#;

#[test]
fn a_principal_completes_users_and_orgs_then_teams_after_the_slash() {
    let fake = t::on(
        t::transport(),
        "GET",
        "/api/v1/user/orgs",
        Canned::json(200, r#"[{"username":"acme","full_name":"Acme"}]"#),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/assignees",
        Canned::json(200, r#"[{"login":"ada","full_name":"Ada"}]"#),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/users/search",
        Canned::json(200, r#"{"data":[{"login":"ada","full_name":"Ada"}]}"#),
    );
    let fake = Arc::new(t::on(fake, "GET", "/api/v1/orgs/acme/teams", Canned::json(200, TEAMS)));
    let found = tab(&["fjo", "branch", "protect", "main", "--add-pusher", ""], &fake);
    for want in ["@me", "acme/"] {
        assert!(found.contains(&want.to_owned()), "{want}: {found:?}");
    }
    // A pusher is anyone on the instance, not one of the repository's assignees: searched for
    // once something is typed.
    assert!(t::calls(&fake, "GET", "/api/v1/repos/o/r/assignees").is_empty());
    let found = tab(&["fjo", "branch", "protect", "main", "--add-pusher", "ad"], &fake);
    assert_eq!(found, ["ada"]);
    let found = tab(&["fjo", "branch", "protect", "main", "--add-pusher", "acme/"], &fake);
    assert_eq!(found, ["acme/core"]);
    // A TeamRef (`activity --team ORG/TEAM`) takes the same org/team form, without the users.
    let found = tab(&["fjo", "activity", "--team", ""], &fake);
    assert!(found.contains(&"acme/".to_owned()) && !found.contains(&"ada".to_owned()), "{found:?}");
}

/// Bug this prevents: a bare-name `--team` offered `org/` and `org/team`, which the command
/// then refuses. It takes the team's name, in the organization the line names, or the
/// repository's owner.
#[test]
fn a_bare_team_completes_names_in_the_organization_the_line_names() {
    let fake = t::on(t::transport(), "GET", "/api/v1/orgs/acme/teams", Canned::json(200, TEAMS));
    let fake = Arc::new(t::on(
        fake,
        "GET",
        "/api/v1/orgs/o/teams",
        Canned::json(200, r#"[{"name":"owners"}]"#),
    ));
    let values = |line: &[&str]| -> Vec<String> {
        tab(line, &fake).into_iter().filter(|v| !v.starts_with('-')).collect()
    };
    assert_eq!(values(&["fjo", "team", "view", "acme", ""]), ["core"]);
    assert_eq!(values(&["fjo", "repo", "create", "acme/x", "--team", ""]), ["core"]);
    assert_eq!(values(&["fjo", "search", "issues", "--owner", "acme", "--team", ""]), ["core"]);
    assert_eq!(values(&["fjo", "org", "member", "add", "acme", "ada", "--team", ""]), ["core"]);
    // With no organization on the line, the checkout's repository owner's.
    assert_eq!(values(&["fjo", "repo", "create", "x", "--team", ""]), ["owners"]);
}

/// Owner-style arguments complete organizations rather than users, whatever their type.
#[test]
fn an_owner_argument_completes_organizations() {
    let fake = Arc::new(t::on(
        t::transport(),
        "GET",
        "/api/v1/user/orgs",
        Canned::json(200, r#"[{"username":"acme"}]"#),
    ));
    for line in [
        &["fjo", "status", "--org", ""][..],
        &["fjo", "repo", "list", ""],
        &["fjo", "search", "repos", "--owner", ""],
    ] {
        let found = tab(line, &fake);
        assert!(found.contains(&"acme".to_owned()), "{line:?}: {found:?}");
    }
}

/// Bug this prevents: `issue view <TAB>` outside a checkout reading the keyring though it has no
/// repository to ask about. Whether a request exists is settled before any credential is.
#[test]
fn nothing_to_ask_reads_no_credential() {
    let fake = silent();
    let not_a_repo = forgejo_core::context::git::FakeGit::not_a_repo;
    let before = crate::runtime::testing::runtimes_built();
    tab_with(Shell::Fish, &["fjo", "issue", "view", ""], &fake, not_a_repo);
    assert_eq!(
        crate::runtime::testing::runtimes_built(),
        before,
        "a runtime (and so the credential) was built for a line with nothing to ask"
    );
    assert!(fake.calls().is_empty());
    // In a checkout there is something to ask, and a runtime is built: the test can tell.
    tab_with(Shell::Fish, &["fjo", "issue", "view", ""], &fake, t::checkout);
    assert!(crate::runtime::testing::runtimes_built() > before);
}

#[test]
fn repo_completes_remotes_without_a_request_first() {
    let found = tab(&["fjo", "repo", "view", ""], &silent());
    assert!(found.contains(&"o/r".to_owned()), "{found:?}");
}

#[test]
fn an_unknown_host_in_dash_r_sends_nothing() {
    let fake = silent();
    let found = tab(&["fjo", "-R", "other.example/o/r", "issue", "view", ""], &fake);
    assert!(found.iter().all(|f| f.starts_with('-')), "{found:?}");
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    // `--host` naming a host hosts.toml does not save: nothing either.
    let found = tab(&["fjo", "--host", "half.typ", "issue", "view", ""], &fake);
    assert!(found.iter().all(|f| f.starts_with('-')), "{found:?}");
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
}

#[test]
fn api_completion_disabled_sends_nothing() {
    let fake = Arc::new(t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/issues",
        Canned::json(200, ISSUES),
    ));
    seam::configure("api_completion", "disabled");
    let found = tab(&["fjo", "issue", "view", ""], &fake);
    assert!(!found.contains(&"7".to_owned()), "{found:?}");
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
}

/// The address a webhook posts to is often a credential, and a prompt is seen by others.
#[test]
fn a_webhooks_address_is_not_shown_beside_its_id() {
    let body = r#"[{"id":4,"type":"slack","config":{"url":"https://hooks.example/SECRET"}}]"#;
    let fake =
        Arc::new(t::on(t::transport(), "GET", "/api/v1/repos/o/r/hooks", Canned::json(200, body)));
    let found = tab_with(Shell::Fish, &["fjo", "webhook", "delete", ""], &fake, t::checkout);
    let found: Vec<_> = found.iter().filter(|(v, _)| !v.starts_with('-')).collect();
    assert_eq!(found, [&("4".to_owned(), "slack".to_owned())]);
}

#[test]
fn no_credential_sends_nothing() {
    let fake = Arc::new(t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/issues",
        Canned::json(200, ISSUES),
    ));
    seam::credential(crate::runtime::CredentialState::None);
    let found = tab(&["fjo", "issue", "view", ""], &fake);
    assert!(!found.contains(&"7".to_owned()), "{found:?}");
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
}

/// A key in ssh-agent may want a touch, a PIN or a click before it signs, and nobody expects one
/// from a TAB. A key file is read without any.
#[test]
fn a_login_that_signs_with_an_agents_key_sends_nothing() {
    use forgejo_core::config::{SignerKey, StoredSigner};
    use forgejo_core::http::sign::KeyId;
    let fake = Arc::new(t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/issues",
        Canned::json(200, ISSUES),
    ));
    let signed = |key| {
        let key_id = KeyId::parse(&format!("SHA256:{}", "A".repeat(43))).unwrap();
        seam::credential(crate::runtime::CredentialState::Signed {
            source: forgejo_core::error::TokenSource::Env { var: "X".into() },
            signer: StoredSigner { key, key_id },
        });
        tab(&["fjo", "issue", "view", ""], &fake)
    };
    let found = signed(SignerKey::Agent);
    assert!(!found.contains(&"7".to_owned()), "{found:?}");
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    let found = signed(SignerKey::File { path: "/k".into() });
    assert!(found.contains(&"7".to_owned()), "{found:?}");
}

/// Bug this prevents: a checkout on either of two saved hosts asking the active one, which every
/// command refuses to do there. Naming the host settles it.
#[test]
fn a_checkout_on_one_of_two_hosts_asks_neither() {
    fn ssh() -> forgejo_core::context::git::FakeGit {
        forgejo_core::context::git::FakeGit::repo().with_remote("origin", "git@forge.test:o/r.git")
    }
    let fake = Arc::new(t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/issues",
        Canned::json(200, ISSUES),
    ));
    seam::tie();
    let found = tab_with(Shell::Fish, &["fjo", "issue", "view", ""], &fake, ssh);
    assert!(found.iter().all(|(v, _)| v.starts_with('-')), "{found:?}");
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    // Nor for what needs no repository: which of the two the line means is as open.
    let anywhere = Arc::new(t::on(
        t::transport(),
        "GET",
        "/api/v1/gitignore/templates",
        Canned::json(200, r#"["Rust"]"#),
    ));
    let line = ["fjo", "repo", "create", "--gitignore", ""];
    seam::tie();
    assert!(tab_with(Shell::Fish, &line, &anywhere, ssh).is_empty());
    assert!(anywhere.calls().is_empty(), "{:?}", anywhere.calls());
    assert_eq!(tab_with(Shell::Fish, &line, &anywhere, t::checkout)[0].0, "Rust");
    seam::tie();
    let line = ["fjo", "--host", "forge.test", "issue", "view", ""];
    let found = tab_with(Shell::Fish, &line, &fake, ssh);
    assert!(found.iter().any(|(v, _)| v == "7"), "{found:?}");
}

#[test]
fn outside_a_checkout_a_repository_source_asks_nothing() {
    let fake = silent();
    let not_a_repo = forgejo_core::context::git::FakeGit::not_a_repo;
    let found = tab_with(Shell::Fish, &["fjo", "issue", "view", ""], &fake, not_a_repo);
    assert!(found.iter().all(|(v, _)| v.starts_with('-')), "{found:?}");
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
}

#[test]
fn server_text_with_escapes_is_defanged_in_help_and_dropped_as_a_value() {
    let body = r#"[{"name":"ok\u001b]0;owned\u0007","description":"x"},
                   {"name":"fine","description":"evil \u001b[31mred"}]"#;
    let fake =
        Arc::new(t::on(t::transport(), "GET", "/api/v1/repos/o/r/labels", Canned::json(200, body)));
    let found = tab_with(
        Shell::Fish,
        &["fjo", "issue", "edit", "7", "--add-label", ""],
        &fake,
        t::checkout,
    );
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].0, "fine");
    assert!(!found[0].1.contains('\u{1b}'), "{found:?}");
}

/// Writes `found` as `shell`'s script reads it.
fn written(shell: Shell, found: &[CompletionCandidate]) -> String {
    let mut out = Vec::new();
    let protocol = Protocol { ifs: Some("\n".into()), ..Protocol::default() };
    write(shell, found, Within::Bare, &protocol, &mut out).unwrap();
    String::from_utf8(out).unwrap()
}

/// bash and PowerShell insert a candidate as it is, so it is quoted for them; the others quote it
/// themselves, and would quote it twice.
#[test]
fn a_name_with_spaces_and_colons_reaches_every_shell() {
    let found = [
        CompletionCandidate::new("good first issue").help(Some("easy".into())),
        CompletionCandidate::new("kind:bug"),
        CompletionCandidate::new("plain"),
    ];
    assert_eq!(written(Shell::Bash, &found), "good\\ first\\ issue\nkind:bug\nplain");
    assert_eq!(written(Shell::Zsh, &found), "good first issue:easy\nkind\\:bug\nplain");
    assert_eq!(written(Shell::Fish, &found), "good first issue\teasy\nkind:bug\nplain\n");
    assert_eq!(written(Shell::PowerShell, &found), "'good first issue'\teasy\nkind:bug\nplain\n");
    assert_eq!(written(Shell::Elvish, &found), "good first issue\nkind:bug\nplain");
}

/// Names a server might send, each of which bash would split, expand or run as it stands.
const HOSTILE: &[&str] = &[
    "good first",
    "it's",
    "\"q\"",
    "a\\b",
    "a\\",
    "`touch pwned`",
    "$(touch pwned)",
    "$HOME",
    "wow!x",
    "!!",
    "*",
    "a?",
    "[a]",
    "{a,b}",
    "a;touch pwned",
    "a|b",
    "a&b",
    "<a",
    "a>pwned",
    "(a)",
    "~user",
    "#comment",
    "^a^b",
    "a b  c",
];

/// What bash inserts reads back as the name itself, at a bare place and inside quotes left open.
/// `tests/shells.rs` asks bash itself.
#[test]
fn bash_reads_back_every_name_it_was_given() {
    for name in HOSTILE {
        for (open, within) in [("", Within::Bare), ("\"", Within::Double), ("'", Within::Single)] {
            let line = format!("fjo x {open}{}{open}", bash_word(name, within));
            assert_eq!(bash(&line).read().words, ["fjo", "x", *name], "{line}");
        }
        assert_eq!(bash(&format!("fjo x {}", bash_word(name, Within::Bare))).read().words.len(), 3);
    }
    for plain in
        ["größe", "feature/café", "kind:bug", "v1.2.3", "a=b", "x@y", "feature#2", "a~b", "50%"]
    {
        assert_eq!(bash_word(plain, Within::Bare), plain);
    }
}

/// zsh hands over every word as it is typed and fish the one being typed, so a name half typed in
/// quotes is unquoted before it is looked for.
#[test]
fn a_word_typed_in_quotes_is_matched_without_them() {
    for (typed, read) in [
        ("\"good fi", "good fi"),
        ("'good fi", "good fi"),
        (r"good\ fi", "good fi"),
        ("--add-label=\"good fi", "--add-label=good fi"),
        ("plain", "plain"),
        ("", ""),
    ] {
        let mut word = OsString::from(typed);
        unquote(&mut word, Shell::Zsh);
        assert_eq!(word, read, "{typed}");
        let mut word = OsString::from(typed);
        unquote(&mut word, Shell::Fish);
        assert_eq!(word, read, "fish: {typed}");
    }
    // Where the shells differ: fish has escapes in single quotes and no backquotes in double
    // ones, and zsh has `$'…'`.
    for (typed, fish, zsh) in [
        (r"'it\'s", "it's", r"it\s"),
        (r"'back\\s", r"back\s", r"back\\s"),
        (r"'a\", r"a\", r"a\"),
        (r#""a\`b"#, r"a\`b", "a`b"),
        (r"$'it\'s", r"$it's", "it's"),
        (r#"$"a b"#, "$a b", "a b"),
    ] {
        for (shell, read) in [(Shell::Fish, fish), (Shell::Zsh, zsh)] {
            let mut word = OsString::from(typed);
            unquote(&mut word, shell);
            assert_eq!(word, read, "{shell:?}: {typed}");
        }
    }
}

/// Bug this prevents: `$'` read as a `$` and a quote, so nothing matched what was typed in it. A
/// name inserted there is escaped for it.
#[test]
fn bash_completes_inside_ansi_quotes() {
    for name in HOSTILE {
        let line = format!("fjo x $'{}'", bash_word(name, Within::Ansi));
        assert_eq!(bash(&line).read().words, ["fjo", "x", *name], "{line}");
    }
    let open = bash("fjo x --l $'it\\'s").read();
    assert_eq!((open.words[3].as_str(), open.kept, open.within), ("it's", 0, Within::Ansi));
}

/// Bug this prevents: `--body "" --add-label ` read without the empty word, so that the flag was
/// the body and a positional was completed.
#[test]
fn an_empty_quoted_word_is_a_word() {
    assert_eq!(bash("fjo --body \"\" --l ").read().words, ["fjo", "--body", "", "--l", ""]);
    assert_eq!(bash("fjo '' x").read().words, ["fjo", "", "x"]);
}

/// Bug this prevents: `~` names inserted by fish without an escape, and read back as a home
/// directory. After `--flag=` they are not at the start of a word, and are offered.
#[test]
fn fish_is_not_offered_a_name_it_would_misread() {
    let names = ["~root", "\u{3000}ideo", "fine"].map(CompletionCandidate::new);
    assert_eq!(written(Shell::Fish, &names), "fine\n");
    assert_eq!(written(Shell::Zsh, &names).lines().count(), 3);
    assert_eq!(written(Shell::Bash, &names).lines().count(), 3);
    let attached = [CompletionCandidate::new("--add-label=~root")];
    assert_eq!(written(Shell::Fish, &attached), "--add-label=~root\n");
}

/// Bug this prevents: `--repo=o` also completed as the value of every positional, which searched
/// the instance for `--repo=o`. After `--` a word that starts so is a value.
#[test]
fn a_flag_is_not_looked_up_as_the_value_of_a_positional() {
    let fake = silent();
    tab(&["fjo", "repo", "view", "--repo=o"], &fake);
    tab(&["fjo", "workflow", "view", "--repo="], &fake);
    let asked: Vec<String> =
        fake.calls().iter().map(|c| format!("{} {:?}", c.path, c.query)).collect();
    assert!(!asked.iter().any(|u| u.contains("--repo") || u.contains("workflows")), "{asked:?}");
    let fake = silent();
    tab(&["fjo", "repo", "view", "--", "-o"], &fake);
    let asked: Vec<String> =
        fake.calls().iter().map(|c| format!("{} {:?}", c.path, c.query)).collect();
    assert!(asked.iter().any(|u| u.contains("-o")), "{asked:?}");
}

/// A name that starts with `-` is read as a flag however it is quoted, unless it is after
/// `--flag=`; one with a line break in it cannot be typed at all.
#[test]
fn a_name_that_cannot_be_typed_is_not_offered() {
    let body = r#"[{"name":"--force"},{"name":"two\nlines"},{"name":"fine"}]"#;
    let fake =
        Arc::new(t::on(t::transport(), "GET", "/api/v1/repos/o/r/labels", Canned::json(200, body)));
    assert_eq!(tab(&["fjo", "issue", "edit", "7", "--add-label", ""], &fake), ["fine"]);
    assert_eq!(
        tab(&["fjo", "issue", "edit", "7", "--add-label="], &fake),
        ["--add-label=--force", "--add-label=fine"]
    );
}

/// A path naming a checkout completes from `--cwd`, as git will read it; a file the command reads
/// stays relative to the shell's directory.
#[test]
fn a_checkout_path_completes_from_cwd() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("only-in-cwd")).unwrap();
    let cwd = dir.path().to_string_lossy().into_owned();
    let found =
        tab(&["fjo", "--cwd", &cwd, "pr", "checkout", "7", "--worktree", "only"], &silent());
    assert_eq!(found, ["only-in-cwd/"]);
    // Without `--cwd`, the shell's directory (here the crate's), where it does not exist.
    let found = tab(&["fjo", "pr", "checkout", "7", "--worktree", "only"], &silent());
    assert!(found.is_empty(), "{found:?}");
}

/// PowerShell reads a leading `@` as splatting and a `,` as an array: such a value is offered
/// single-quoted, a quote inside doubled, never bare.
#[test]
fn powershell_gets_splat_and_array_values_single_quoted() {
    assert_eq!(powershell_word("plain-name_1.2"), "plain-name_1.2");
    assert_eq!(powershell_word("ada@example.org"), "ada@example.org");
    assert_eq!(powershell_word("@me"), "'@me'");
    assert_eq!(powershell_word("number,title"), "'number,title'");
    assert_eq!(powershell_word("it's"), "'it''s'");
    // PowerShell ends a single-quoted word at a typographic quote as well.
    for quote in ['\u{2018}', '\u{2019}', '\u{201a}', '\u{201b}'] {
        let word = powershell_word(&format!("x{quote}; calc")).into_owned();
        assert_eq!(word, format!("'x{quote}{quote}; calc'"));
    }
    assert_eq!(powershell_word("$HOME"), "'$HOME'");
    assert_eq!(powershell_word("--help"), "--help");
}

/// PowerShell's words come in a variable, the one being completed last, and it keeps what is
/// before the last comma of a list.
#[test]
fn powershell_hands_over_its_words_and_what_it_keeps() {
    let answer = |line: &[&str], kept: &str| {
        let words = line.iter().map(ToString::to_string).collect();
        let powershell = Some(PowerShellWords { words, kept: kept.to_owned() });
        let protocol = Protocol { powershell, ..Protocol::default() };
        let mut out = Vec::new();
        let argv = words_of_the_script();
        respond(Shell::PowerShell, &argv, &protocol, None, &mut out).unwrap();
        crate::session::begin(&crate::global::GlobalOpts::default());
        String::from_utf8(out).unwrap()
    };
    let words_seen = answer(&["fjo", "issue", "list", "--json=title,numb"], "--json=title,");
    assert!(words_seen.starts_with("number\n"), "{words_seen}");
    assert!(answer(&["fjo", "issue", "list", "--json=numb"], "").starts_with("--json=number\n"));
}

fn words_of_the_script() -> Vec<OsString> {
    words(&["fjo", "--", "fjo"])
}

#[test]
fn bash_reads_the_cursor_from_the_protocol() {
    seam::install(seam::Seam { transport: silent(), git: t::checkout });
    let mut out = Vec::new();
    let protocol = Protocol { index: Some(2), ifs: Some("\u{b}".into()), ..Protocol::default() };
    respond(Shell::Bash, &words(&["fjo", "--", "fjo", "issue", ""]), &protocol, None, &mut out)
        .unwrap();
    seam::clear();
    crate::session::begin(&crate::global::GlobalOpts::default());
    let text = String::from_utf8(out).unwrap();
    let found: Vec<&str> = text.split('\u{b}').collect();
    assert!(found.contains(&"view") && found.contains(&"list"), "{found:?}");
}

#[test]
fn an_unknown_shell_is_a_usage_error() {
    let e = super::answer(std::ffi::OsStr::new("tcsh"), &words(&["fjo", "--", "fjo", ""]))
        .expect_err("refused");
    assert_eq!(e.exit_code(), 2);
    assert!(e.to_string().contains("FJO_COMPLETE") && e.to_string().contains("bash"), "{e}");
}

/// Bug this prevents: a session with the variable left set in it, where every `fjo` answered as a
/// completion and exited 0 without doing anything.
#[test]
fn only_a_line_the_scripts_send_is_a_request() {
    let asks = |name: &str, line: &[&str]| asked(name.into(), &words(line)).is_some();
    assert!(asks("bash", &["fjo", "--", "fjo", ""]));
    for line in [
        &["fjo"][..],
        &["fjo", "--"],
        &["fjo", "issue", "create", "--title", "x"],
        &["fjo", "alias", "set", "x", "--", "issue"],
    ] {
        assert!(!asks("powershell", line), "{line:?}");
    }
    assert!(!asks("", &["fjo", "--", "fjo"]) && !asks("0", &["fjo", "--", "fjo"]));
}

/// Bug this prevents: each argument the word could be waiting its own second and a half. What is
/// left is one time for all of them, and git's ends before it.
#[test]
fn one_end_for_everything_a_tab_looks_up() {
    let fake = Arc::new(t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/labels",
        Canned::json(200, r#"[{"name":"bug"}]"#),
    ));
    seam::install(seam::Seam { transport: fake, git: t::checkout });
    let line = words(&["fjo", "issue", "edit", "7", "--add-label", ""]);
    let mut ctx = Context::read(Shell::Fish, line, 5, &super::super::root());
    let label = |ctx: &Context| {
        super::super::api::fetch(ctx, sources::Source::Label, "add_label", "").len()
    };
    assert_eq!(label(&ctx), 1);
    assert!(ctx.git_until() < ctx.until);
    ctx.until = std::time::Instant::now();
    assert_eq!(label(&ctx), 0);
    seam::clear();
}

/// Every leaf of the tree completes, at its first argument, without a panic, offers `--help`,
/// and sends nothing an unconfigured instance would have to answer.
#[test]
fn every_leaf_completes_without_panicking() {
    fn leaves(cmd: &clap::Command, path: &[String], out: &mut Vec<Vec<String>>) {
        for sub in cmd.get_subcommands().filter(|s| !(path.is_empty() && s.get_name() == "raw")) {
            let mut deeper = path.to_vec();
            deeper.push(sub.get_name().to_owned());
            if sub.has_subcommands() {
                leaves(sub, &deeper, out);
            } else {
                out.push(deeper);
            }
        }
    }
    let mut all = Vec::new();
    leaves(&super::super::root(), &[], &mut all);
    // Each builds the whole tree, so they are shared out.
    let workers = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
    std::thread::scope(|scope| {
        for share in all.chunks(all.len().div_ceil(workers)) {
            scope.spawn(move || {
                seam::install(seam::Seam { transport: silent(), git: t::checkout });
                for leaf in share {
                    let mut line = vec!["fjo"];
                    line.extend(leaf.iter().map(String::as_str));
                    line.push("");
                    let found = complete(Shell::Fish, words(&line), line.len() - 1, None);
                    let has_help = found.iter().any(|c| c.get_value() == "--help");
                    let named = leaf.join(" ");
                    assert!(has_help || named == "help", "fjo {named} <TAB> offers no --help");
                }
            });
        }
    });
}

fn bash(line: &str) -> BashLine {
    BashLine {
        line: line.to_owned(),
        point: line.len(),
        wordbreaks: " \t\n\"'@><=;|&(:".to_owned(),
    }
}

#[test]
fn bash_words_are_read_from_the_line_not_split_at_its_break_characters() {
    assert_eq!(
        bash("fjo -R localhost:3000/o/r issue v").read().words,
        ["fjo", "-R", "localhost:3000/o/r", "issue", "v"]
    );
    assert_eq!(
        bash("fjo issue list --json=num").read().words,
        ["fjo", "issue", "list", "--json=num"]
    );
    assert_eq!(bash("fjo issue view ").read().words, ["fjo", "issue", "view", ""]);
    assert_eq!(bash("fjo x 'good fi").read().words, ["fjo", "x", "good fi"]);
    assert_eq!(bash(r#"fjo x a\ b "c d" e"#).read().words, ["fjo", "x", "a b", "c d", "e"]);
    let mut cut = bash("fjo issue view 12");
    cut.point = "fjo issue".chars().count();
    assert_eq!(cut.read().words, ["fjo", "issue"]);
    let kept = |line: &str| {
        let read = bash(line).read();
        read.words.last().map(|w| w[..read.kept].to_owned()).unwrap_or_default()
    };
    assert_eq!(kept("fjo -R localhost:30"), "localhost:");
    assert_eq!(kept("fjo x --json=a"), "--json=");
    assert_eq!(kept("fjo x ada@ex"), "ada@");
    assert_eq!(kept("fjo x plain"), "");
}

/// Bug this prevents: the break found by searching the unquoted word, so a `:` the user quoted
/// or escaped (which readline does not break at) stripped `kind:` from candidates readline then
/// inserted after `kind`. The break is found in the raw line.
#[test]
fn bash_breaks_only_where_readline_does() {
    let kept = |line: &str| {
        let read = bash(line).read();
        (read.words.last().cloned().unwrap_or_default(), read.kept)
    };
    // Inside a quote still open: what came before the quote.
    assert_eq!(kept(r#"fjo x --add-label "kind:b"#), ("kind:b".to_owned(), 0));
    assert_eq!(kept(r#"fjo x --json="num"#), ("--json=num".to_owned(), "--json=".len()));
    // Escaped, or in a quote now closed: no break.
    assert_eq!(kept(r"fjo x kind\:b"), ("kind:b".to_owned(), 0));
    assert_eq!(kept(r#"fjo x "kind:"b"#), ("kind:b".to_owned(), 0));
    // A break after the closed quote still counts.
    assert_eq!(kept(r#"fjo x "a b":c"#), ("a b:c".to_owned(), "a b:".len()));
}

/// Inside double quotes bash keeps a backslash unless it escapes `$`, a backtick, `"`, `\` or a
/// newline.
#[test]
fn bash_keeps_a_backslash_inside_double_quotes_unless_it_escapes() {
    assert_eq!(bash(r#"fjo x "a\b""#).read().words, ["fjo", "x", r"a\b"]);
    assert_eq!(bash(r#"fjo x "a\$b\"c""#).read().words, ["fjo", "x", r#"a$b"c"#]);
    assert_eq!(bash(r"fjo x a\b").read().words, ["fjo", "x", "ab"]);
}

/// Bug this prevents: `--json=num<TAB>` in bash read as `--json`, `=`, `num`, and a candidate
/// handed back whole, which readline would put after the `=` it already has.
#[test]
fn bash_completes_after_a_break_character_as_readline_inserts_it() {
    seam::install(seam::Seam { transport: silent(), git: t::checkout });
    let protocol = Protocol {
        index: Some(4),
        ifs: Some("\n".into()),
        bash: Some(bash("fjo issue list --json=numb")),
        ..Protocol::default()
    };
    let mut out = Vec::new();
    let argv = words(&["fjo", "--", "fjo", "issue", "list", "--json", "=", "numb"]);
    respond(Shell::Bash, &argv, &protocol, None, &mut out).unwrap();
    let protocol = Protocol {
        index: Some(3),
        ifs: Some("\n".into()),
        bash: Some(bash("fjo --repo=forge.test:o")),
        ..Protocol::default()
    };
    let mut out2 = Vec::new();
    respond(Shell::Bash, &words(&["fjo", "--", "fjo"]), &protocol, None, &mut out2).unwrap();
    seam::clear();
    crate::session::begin(&crate::global::GlobalOpts::default());
    assert_eq!(String::from_utf8(out).unwrap(), "number");
    // A value after `:` keeps only what follows it; nothing here starts with `forge.test:o`.
    assert_eq!(String::from_utf8(out2).unwrap(), "");
}

/// Bug this prevents: `-R host/owner<TAB>` completing nothing. A saved host typed first is
/// looked up there and given back on each candidate; a host `hosts.toml` does not save is asked
/// nothing.
#[test]
fn a_repository_typed_with_its_host_completes_on_that_host() {
    let fake = Arc::new(t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/search",
        Canned::json(
            200,
            r#"{"data":[{"full_name":"o/r","description":"x"},{"full_name":"p/q"}]}"#,
        ),
    ));
    let found = tab(&["fjo", "-R", "forge.test/o"], &fake);
    assert_eq!(t::calls(&fake, "GET", "/api/v1/repos/search")[0].query_param("q"), Some("o"));
    assert!(found.contains(&"forge.test/o/r".to_owned()), "{found:?}");
    assert!(!found.iter().any(|f| f.contains("p/q")), "{found:?}");
    let before = fake.calls().len();
    let found = tab(&["fjo", "-R", "localhost:3000/o"], &fake);
    assert!(found.is_empty(), "{found:?}");
    assert_eq!(fake.calls().len(), before, "an unsaved host was asked");
}

/// A page of boards as Forgejo renders it, with one open board of this title.
fn board_page(title: &str) -> Canned {
    let page = format!(
        r#"<div class="milestone-list"><li class="milestone-card">
        <a class="muted tw-break-anywhere" href="/o/r/projects/3">{title}</a>
        <a data-url="/o/r/projects/3/close">Close</a></li></div>"#
    );
    Canned::html(200, page)
}

/// Putting an issue on a board offers the repository's boards and its owner's; `fjo project
/// --owner X` offers X's alone. All of them are read from the web pages, and with no web session
/// nothing is.
#[test]
fn boards_come_from_the_repository_and_its_owner() {
    let fake = t::on(t::transport(), "GET", "/o/r/projects", board_page("Repo &amp; board"));
    let fake = t::on(fake, "GET", "/o/-/projects", board_page("Owner board"));
    let fake = Arc::new(t::on(fake, "GET", "/acme/-/projects", board_page("Acme board")));
    let values = |line: &[&str]| -> Vec<String> {
        let mut found: Vec<String> =
            tab(line, &fake).into_iter().filter(|v| !v.starts_with('-')).collect();
        found.sort();
        found
    };
    let line = ["fjo", "issue", "edit", "7", "--project", ""];
    assert_eq!(values(&line), ["Owner board", "Repo & board"]);
    assert_eq!(values(&["fjo", "project", "view", ""]), ["Repo & board"]);
    assert_eq!(values(&["fjo", "project", "view", "--owner", "acme", ""]), ["Acme board"]);
    let before = fake.calls().len();
    seam::web_session_of(None);
    assert!(values(&line).is_empty());
    assert_eq!(fake.calls().len(), before);
}

/// A lapsed web session answers with the sign-in page: no boards, and no signing in again.
#[test]
fn a_lapsed_web_session_is_not_renewed_for_a_tab() {
    let lapsed = Canned::text(303, "").with_header("location", "/user/login");
    let fake = Arc::new(t::on(t::transport(), "GET", "/o/r/projects", lapsed));
    let found = tab(&["fjo", "project", "view", ""], &fake);
    assert!(found.iter().all(|v| v.starts_with('-')), "{found:?}");
    assert!(fake.calls().iter().all(|c| c.path.starts_with("/o/r/projects")), "{:?}", fake.calls());
}

/// The commands only Forgejo has: quotas from the instance's lists, a workflow to switch off from
/// the first workflow directory there is, a run by its id with the number the page shows.
#[test]
fn forgejos_own_commands_complete() {
    let named = |name: &str| Canned::json(200, format!(r#"[{{"name":"{name}"}}]"#));
    let fake = t::on(t::transport(), "GET", "/api/v1/admin/quota/rules", named("size"));
    let fake = t::on(fake, "GET", "/api/v1/admin/quota/groups", named("free"));
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/contents/.forgejo/workflows",
        Canned::json(
            200,
            r#"[{"name":"ci.yml","path":".forgejo/workflows/ci.yml","type":"file"},
                {"name":"notes.md","path":".forgejo/workflows/notes.md","type":"file"}]"#,
        ),
    );
    let fake = Arc::new(t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/actions/runs",
        Canned::json(
            200,
            r#"{"workflow_runs":[{"id":91,"index_in_repo":4,"title":"Fix it","status":"success"}]}"#,
        ),
    ));
    let values = |line: &[&str]| -> Vec<(String, String)> {
        let mut line = vec!["fjo"].into_iter().chain(line.iter().copied()).collect::<Vec<_>>();
        line.push("");
        tab_with(Shell::Fish, &line, &fake, t::checkout)
            .into_iter()
            .filter(|(v, _)| !v.starts_with('-'))
            .collect()
    };
    let bare = |v: &str| (v.to_owned(), String::new());
    assert_eq!(values(&["quota", "rules", "delete"]), [bare("size")]);
    assert_eq!(values(&["quota", "groups", "view"]), [bare("free")]);
    assert_eq!(values(&["quota", "groups", "add-rule", "free"]), [bare("size")]);
    let ci = ("ci.yml".to_owned(), ".forgejo/workflows/ci.yml".to_owned());
    assert_eq!(values(&["workflow", "disable"]), [ci]);
    assert_eq!(values(&["run", "delete"]), [("91".to_owned(), "#4 success · Fix it".to_owned())]);
}

/// An owner is offered as the signed-in user, the user's organizations, and once something is
/// typed, the users whose names match.
#[test]
fn an_owner_completes_you_your_orgs_and_matching_users() {
    let fake = t::on(
        t::transport(),
        "GET",
        "/api/v1/user/orgs",
        Canned::json(200, r#"[{"username":"acme"}]"#),
    );
    let fake = t::on(fake, "GET", "/api/v1/user", Canned::json(200, r#"{"login":"tester"}"#));
    let fake = Arc::new(t::on(
        fake,
        "GET",
        "/api/v1/users/search",
        Canned::json(200, r#"{"data":[{"login":"ada"},{"login":"adam"}]}"#),
    ));
    let found = tab(&["fjo", "repo", "list", ""], &fake);
    assert!(
        found.contains(&"acme".to_owned()) && found.contains(&"tester".to_owned()),
        "{found:?}"
    );
    assert!(t::calls(&fake, "GET", "/api/v1/users/search").is_empty(), "searched for nothing");
    let found = tab(&["fjo", "repo", "list", "ad"], &fake);
    assert_eq!(found, ["ada", "adam"]);
    assert_eq!(t::calls(&fake, "GET", "/api/v1/users/search")[0].query_param("q"), Some("ad"));
}

/// Bug this prevents: `pr reopen <TAB>` offering merged pull requests, which are closed too and
/// cannot be reopened.
#[test]
fn pr_reopen_offers_no_merged_pull_request() {
    let body = r#"[{"number":3,"title":"closed","merged":false},{"number":4,"title":"merged","merged":true}]"#;
    let fake =
        Arc::new(t::on(t::transport(), "GET", "/api/v1/repos/o/r/pulls", Canned::json(200, body)));
    let values = |line: &[&str]| -> Vec<String> {
        tab(line, &fake).into_iter().filter(|v| !v.starts_with('-')).collect()
    };
    assert_eq!(values(&["fjo", "pr", "reopen", ""]), ["3"]);
    assert_eq!(values(&["fjo", "pr", "view", ""]), ["3", "4"]);
}

/// Bug this prevents: every user argument offered the repository's assignees, which an author,
/// a member to add or a user to block need not be. Only `--assignee` and `--reviewer` are; every
/// other user is searched for once something is typed.
#[test]
fn only_assignee_arguments_offer_the_repositorys_assignees() {
    let fake = t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/assignees",
        Canned::json(200, r#"[{"login":"ann"}]"#),
    );
    let fake = Arc::new(t::on(
        fake,
        "GET",
        "/api/v1/users/search",
        Canned::json(200, r#"{"data":[{"login":"anton"}]}"#),
    ));
    let values = |line: &[&str]| -> Vec<String> {
        tab(line, &fake).into_iter().filter(|v| !v.starts_with('-')).collect()
    };
    assert_eq!(values(&["fjo", "issue", "edit", "7", "--add-assignee", "an"]), ["ann", "anton"]);
    let before = t::calls(&fake, "GET", "/api/v1/repos/o/r/assignees").len();
    assert_eq!(values(&["fjo", "issue", "list", "--author", "an"]), ["anton"]);
    assert_eq!(t::calls(&fake, "GET", "/api/v1/repos/o/r/assignees").len(), before);
    // Nothing typed, no search: an instance's every user is no list for a prompt.
    let searched = t::calls(&fake, "GET", "/api/v1/users/search").len();
    assert_eq!(values(&["fjo", "issue", "list", "--author", ""]), ["@me"]);
    assert_eq!(t::calls(&fake, "GET", "/api/v1/users/search").len(), searched);
}

/// Where a route filters on the server, the typed text goes with the request, so a match older
/// than the newest 50 is still found: repositories by `q`, milestones by `name`. A route that does
/// not know the parameter is not sent one.
#[test]
fn typed_text_is_sent_where_the_server_filters() {
    let fake = t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/search",
        Canned::json(200, r#"{"data":[{"full_name":"acme/widget"}]}"#),
    );
    let fake = t::on(fake, "GET", "/api/v1/users/acme", Canned::json(200, r#"{"id":42}"#));
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/branches",
        Canned::json(200, r#"[{"name":"feature-x"}]"#),
    );
    let fake = t::on(fake, "GET", "/api/v1/repos/o/r/tags", Canned::json(200, "[]"));
    let fake = Arc::new(t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/milestones",
        Canned::json(200, r#"[{"title":"v1.0"}]"#),
    ));
    let last = |path: &str, key: &str| -> Option<String> {
        t::calls(&fake, "GET", path).last().and_then(|c| c.query_param(key).map(str::to_owned))
    };
    assert_eq!(
        tab(&["fjo", "repo", "view", "wid"], &fake),
        Vec::<String>::new(),
        "prefix-filtered"
    );
    assert_eq!(last("/api/v1/repos/search", "q").as_deref(), Some("wid"));
    // `owner/na`: the owner's id first, then its own repositories searched for `na`.
    assert!(tab(&["fjo", "repo", "view", "acme/wid"], &fake).contains(&"acme/widget".to_owned()));
    assert_eq!(last("/api/v1/repos/search", "q").as_deref(), Some("wid"));
    assert_eq!(last("/api/v1/repos/search", "uid").as_deref(), Some("42"));
    assert_eq!(last("/api/v1/repos/search", "exclusive").as_deref(), Some("true"));
    // `owner/`: its newest, with no search.
    tab(&["fjo", "repo", "view", "acme/"], &fake);
    assert_eq!(last("/api/v1/repos/search", "q"), None);
    assert_eq!(last("/api/v1/repos/search", "sort").as_deref(), Some("created"));
    assert_eq!(last("/api/v1/repos/search", "order").as_deref(), Some("desc"));
    tab(&["fjo", "branch", "view", "feat"], &fake);
    assert_eq!(last("/api/v1/repos/o/r/branches", "q"), None);
    tab(&["fjo", "issue", "edit", "7", "--milestone", "v1"], &fake);
    assert_eq!(last("/api/v1/repos/o/r/milestones", "name").as_deref(), Some("v1"));
    // Nothing typed, nothing sent.
    tab(&["fjo", "issue", "edit", "7", "--milestone", ""], &fake);
    assert_eq!(last("/api/v1/repos/o/r/milestones", "name"), None);
}

/// Bug this prevents: every answer waited for before any is offered, so one slow request loses
/// the others' candidates too. One request here is never answered; the other's candidates arrive
/// all the same, with no clock in it.
#[test]
fn a_slow_request_loses_only_its_own_candidates() {
    use forgejo_core::http::Transport;
    use forgejo_core::http::transport::{HttpRequest, Response};
    use futures::future::BoxFuture;

    #[derive(Debug)]
    struct Holding(FakeTransport);

    impl Transport for Holding {
        fn execute(&self, req: HttpRequest) -> BoxFuture<'_, forgejo_core::Result<Response>> {
            match req.url.path().ends_with("/tags") {
                true => Box::pin(std::future::pending()),
                false => self.0.execute(req),
            }
        }

        fn name(&self) -> &'static str {
            "holding"
        }
    }

    let body = r#"[{"name":"fast-branch"}]"#;
    let fake = t::on(t::transport(), "GET", "/api/v1/repos/o/r/branches", Canned::json(200, body));
    seam::install(seam::Seam { transport: Arc::new(Holding(fake)), git: t::checkout });
    let rt = crate::runtime::Runtime::new(&crate::global::GlobalOpts::default()).unwrap();
    seam::clear();
    let names: super::super::api::Read =
        |v| vec![super::super::sources::Item::new(v[0]["name"].as_str().unwrap(), "")];
    let asks =
        ["tags", "branches"].map(|what| (format!("/repos/o/r/{what}"), Vec::new(), names)).to_vec();
    let (tx, rx) = std::sync::mpsc::channel();
    crate::runtime::block_on_value(async {
        let mut gathering = std::pin::pin!(super::super::api::gather(rt.client(), asks, &tx));
        // Polled until the one answer is in; the other never is, so it does not end.
        let found = std::future::poll_fn(|cx| {
            assert!(gathering.as_mut().poll(cx).is_pending(), "it did not wait for the held one");
            match rx.try_recv() {
                Ok(items) => std::task::Poll::Ready(items),
                Err(_) => std::task::Poll::Pending,
            }
        });
        assert_eq!(found.await, [super::super::sources::Item::new("fast-branch", "")]);
    });
}
