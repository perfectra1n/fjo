//! `fjo doctor` as a whole command line, against the test seam's instance.

use std::sync::Arc;

use forgejo_core::http::transport::{Canned, FakeTransport};

use crate::cmd::support::testing::{self as t, run_captured};
use crate::runtime::{CredentialState, testing as seam};

const VERSION: &str = r#"{"version":"999.0.0+gitea-1.22.0"}"#;
const USER: &str = r#"{"id":1,"login":"tester","is_admin":false}"#;
const REPO: &str = r#"{"id":3,"name":"r","full_name":"o/r","default_branch":"main",
    "archived":false,"mirror":false,"permissions":{"admin":false,"push":true,"pull":true}}"#;

fn healthy() -> FakeTransport {
    let fake = t::on(t::transport(), "GET", "/api/v1/version", Canned::json(200, VERSION));
    let fake = t::on(fake, "GET", "/api/v1/user", Canned::json(200, USER));
    t::on(fake, "GET", "/api/v1/repos/o/r", Canned::json(200, REPO))
}

/// Each row's `name status`, from `--json name,status`.
fn statuses(out: &str) -> Vec<(String, String)> {
    let v: serde_json::Value = serde_json::from_str(out).unwrap_or_else(|e| panic!("{e}: {out}"));
    v.as_array()
        .unwrap()
        .iter()
        .map(|c| (c["name"].as_str().unwrap().to_owned(), c["status"].as_str().unwrap().to_owned()))
        .collect()
}

fn status_of<'a>(rows: &'a [(String, String)], name: &str) -> &'a str {
    rows.iter().find(|(n, _)| n == name).map_or("<absent>", |(_, s)| s.as_str())
}

#[test]
fn a_healthy_checkout_passes_every_network_check() {
    let fake = Arc::new(healthy());
    let (result, out) =
        run_captured(&["doctor", "--json", "name,status"], fake.clone(), t::checkout);
    result.unwrap();
    let rows = statuses(&out);
    for name in ["instance", "account", "repository", "host"] {
        assert_eq!(status_of(&rows, name), "ok", "{name}: {out}");
    }
    let names: Vec<&str> = rows.iter().map(|(n, _)| n.as_str()).collect();
    let mut sorted = names.clone();
    sorted.sort_by_key(|n| super::check::CheckName::VALUES.iter().position(|v| v == n));
    assert_eq!(names, sorted, "rows come in report order");
    // Exactly the three reads, to the selected host.
    assert_eq!(
        t::requests(&fake),
        ["GET /api/v1/user", "GET /api/v1/repos/o/r"],
        "plus /version, which requests() leaves out"
    );
    assert_eq!(t::calls(&fake, "GET", "/api/v1/version").len(), 1);
}

#[test]
fn offline_sends_nothing() {
    let fake = Arc::new(t::transport());
    let (result, out) =
        run_captured(&["doctor", "--offline", "--json", "name,status"], fake.clone(), t::checkout);
    result.unwrap();
    let rows = statuses(&out);
    for name in ["instance", "account", "repository"] {
        assert_eq!(status_of(&rows, name), "skipped", "{name}: {out}");
    }
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
}

#[test]
fn a_failed_check_exits_1_after_printing_the_report() {
    let fake = t::on(t::transport(), "GET", "/api/v1/version", Canned::json(200, VERSION));
    let fake = Arc::new(t::on(
        fake,
        "GET",
        "/api/v1/user",
        Canned::json(401, r#"{"message":"bad token"}"#),
    ));
    let (result, out) =
        run_captured(&["doctor", "--json", "name,status,fix"], fake.clone(), t::checkout);
    let e = result.expect_err("the account check failed");
    assert_eq!(e.exit_code(), 1);
    assert!(e.to_string().contains("of"), "{e}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let account = v.as_array().unwrap().iter().find(|c| c["name"] == "account").unwrap();
    assert_eq!(account["status"], "failed", "{out}");
    assert!(account["fix"].as_str().is_some_and(|f| f.starts_with("fjo ")), "{out}");
    let repository = v.as_array().unwrap().iter().find(|c| c["name"] == "repository").unwrap();
    assert_eq!(repository["status"], "skipped", "{out}");
    assert!(t::calls(&fake, "GET", "/api/v1/repos/o/r").is_empty());
}

#[test]
fn an_unreachable_instance_skips_account_and_repository() {
    let fake = Arc::new(t::on(t::transport(), "GET", "/api/v1/version", Canned::json(502, "{}")));
    let (result, out) =
        run_captured(&["doctor", "--json", "name,status"], fake.clone(), t::checkout);
    assert_eq!(result.expect_err("failed").exit_code(), 1);
    let rows = statuses(&out);
    assert_eq!(status_of(&rows, "instance"), "failed", "{out}");
    assert_eq!(status_of(&rows, "account"), "skipped", "{out}");
    assert_eq!(status_of(&rows, "repository"), "skipped", "{out}");
    assert!(t::calls(&fake, "GET", "/api/v1/user").is_empty());
}

#[test]
fn require_signin_instance_answers_signed_in_only() {
    // An instance that refuses /version to this credential still answered.
    let fake = t::on(t::transport(), "GET", "/api/v1/version", Canned::json(401, "{}"));
    let fake = t::on(fake, "GET", "/api/v1/user", Canned::json(200, USER));
    let fake = Arc::new(t::on(fake, "GET", "/api/v1/repos/o/r", Canned::json(200, REPO)));
    let (result, out) = run_captured(&["doctor", "--json", "name,status"], fake, t::checkout);
    result.unwrap();
    assert_eq!(status_of(&statuses(&out), "instance"), "ok", "{out}");
}

#[test]
fn expired_oauth_is_reported_not_refreshed() {
    let fake = t::on(t::transport(), "GET", "/api/v1/version", Canned::json(200, VERSION));
    let fake = Arc::new(t::on(fake, "GET", "/api/v1/repos/o/r", Canned::json(200, REPO)));
    seam::credential(CredentialState::Oauth {
        source: forgejo_core::error::TokenSource::Keyring { entry: "fjo:tester@forge.test".into() },
        expires_at: jiff::Timestamp::UNIX_EPOCH,
        renewable: true,
    });
    let (result, out) =
        run_captured(&["doctor", "--json", "name,status"], fake.clone(), t::checkout);
    result.unwrap();
    assert_eq!(status_of(&statuses(&out), "account"), "warning", "{out}");
    // No refresh, and no GET /user with a token known to have lapsed.
    assert!(t::calls(&fake, "POST", "/login/oauth/access_token").is_empty());
    assert!(t::calls(&fake, "GET", "/api/v1/user").is_empty());
}

#[test]
fn no_credential_fails_the_account_with_the_login_command() {
    let fake =
        Arc::new(t::on(t::transport(), "GET", "/api/v1/version", Canned::json(200, VERSION)));
    seam::credential(CredentialState::None);
    let (result, out) = run_captured(&["doctor", "--json", "name,status,fix"], fake, t::checkout);
    assert_eq!(result.expect_err("failed").exit_code(), 1);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let account = v.as_array().unwrap().iter().find(|c| c["name"] == "account").unwrap();
    assert!(account["fix"].as_str().unwrap().contains("fjo auth login"), "{out}");
}

#[test]
fn archived_repository_is_a_warning() {
    let archived = REPO.replace(r#""archived":false"#, r#""archived":true"#);
    let fake = t::on(t::transport(), "GET", "/api/v1/version", Canned::json(200, VERSION));
    let fake = t::on(fake, "GET", "/api/v1/user", Canned::json(200, USER));
    let fake = Arc::new(t::on(fake, "GET", "/api/v1/repos/o/r", Canned::json(200, archived)));
    let (result, out) =
        run_captured(&["doctor", "--json", "name,status,detail"], fake, t::checkout);
    result.unwrap();
    assert!(out.contains("archived"), "{out}");
    assert_eq!(status_of(&statuses(&out), "repository"), "warning", "{out}");
}

#[test]
fn outside_a_checkout_the_repository_is_skipped() {
    let fake = t::on(t::transport(), "GET", "/api/v1/version", Canned::json(200, VERSION));
    let fake = Arc::new(t::on(fake, "GET", "/api/v1/user", Canned::json(200, USER)));
    let not_a_repo = forgejo_core::context::git::FakeGit::not_a_repo;
    let (result, out) = run_captured(&["doctor", "--json", "name,status"], fake, not_a_repo);
    result.unwrap();
    assert_eq!(status_of(&statuses(&out), "repository"), "skipped", "{out}");
}

/// The same run with `--dry-run`: the same rows.
#[test]
fn dry_run_doctor_is_identical() {
    let argv = ["doctor", "--json", "name,status"];
    let (plain, a) = run_captured(&argv, Arc::new(healthy()), t::checkout);
    plain.unwrap();
    let dry = ["--dry-run", "doctor", "--json", "name,status"];
    let (ran, b) = run_captured(&dry, Arc::new(healthy()), t::checkout);
    ran.unwrap();
    assert_eq!(statuses(&b), statuses(&a));
}

#[test]
fn the_human_report_has_a_mark_a_name_and_a_fix() {
    let fake = t::on(t::transport(), "GET", "/api/v1/version", Canned::json(200, VERSION));
    let fake = Arc::new(t::on(fake, "GET", "/api/v1/user", Canned::json(401, "{}")));
    let (result, out) = run_captured(&["doctor"], fake, t::checkout);
    assert!(result.is_err());
    // Piped: `status name detail fix`, tab-separated, one line per check.
    let account = out.lines().find(|l| l.split('\t').nth(1) == Some("account")).unwrap_or_default();
    let cells: Vec<&str> = account.split('\t').collect();
    assert_eq!(cells.first(), Some(&"failed"), "{out}");
    assert!(cells.get(3).is_some_and(|f| f.starts_with("fjo ")), "{out}");
}

/// Bug this prevents: a checkout whose remote is on a host fjo does not know reported as "not
/// in a checkout", hiding the remedy every command here would print.
#[test]
fn a_checkout_whose_repository_cannot_be_resolved_fails_with_the_way_out() {
    let fake = t::on(t::transport(), "GET", "/api/v1/version", Canned::json(200, VERSION));
    let fake = Arc::new(t::on(fake, "GET", "/api/v1/user", Canned::json(200, USER)));
    fn elsewhere() -> forgejo_core::context::git::FakeGit {
        forgejo_core::context::git::FakeGit::repo()
            .with_remote("origin", "https://other.example/o/r.git")
    }
    let (result, out) =
        run_captured(&["doctor", "--json", "name,status,detail,fix"], fake, elsewhere);
    assert_eq!(result.expect_err("failed").exit_code(), 1);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let repo = v.as_array().unwrap().iter().find(|c| c["name"] == "repository").unwrap();
    assert_eq!(repo["status"], "failed", "{out}");
    assert!(repo["detail"].as_str().unwrap().contains("other.example"), "{out}");
    let login = "`fjo auth login --host other.example`";
    assert!(repo["detail"].as_str().unwrap().contains(login), "{out}");
    assert!(repo["fix"].is_null(), "it may be no Forgejo at all: {out}");
}

/// A renewable OAuth session past its expiry still lets the repository be asked about; a
/// refusal of the lapsed token is a warning, not a failure the next command would not have.
#[test]
fn an_expired_renewable_session_still_checks_the_repository() {
    let fake = t::on(t::transport(), "GET", "/api/v1/version", Canned::json(200, VERSION));
    let fake = Arc::new(t::on(fake, "GET", "/api/v1/repos/o/r", Canned::json(200, REPO)));
    seam::credential(CredentialState::Oauth {
        source: forgejo_core::error::TokenSource::Keyring { entry: "fjo:tester@forge.test".into() },
        expires_at: jiff::Timestamp::UNIX_EPOCH,
        renewable: true,
    });
    let (result, out) =
        run_captured(&["doctor", "--json", "name,status"], fake.clone(), t::checkout);
    result.unwrap();
    assert_eq!(status_of(&statuses(&out), "repository"), "ok", "{out}");
    assert_eq!(t::calls(&fake, "GET", "/api/v1/repos/o/r").len(), 1);

    let fake = t::on(t::transport(), "GET", "/api/v1/version", Canned::json(200, VERSION));
    let fake = Arc::new(t::on(fake, "GET", "/api/v1/repos/o/r", Canned::json(401, "{}")));
    seam::credential(CredentialState::Oauth {
        source: forgejo_core::error::TokenSource::Keyring { entry: "fjo:tester@forge.test".into() },
        expires_at: jiff::Timestamp::UNIX_EPOCH,
        renewable: true,
    });
    let (result, out) = run_captured(&["doctor", "--json", "name,status"], fake, t::checkout);
    result.unwrap();
    assert_eq!(status_of(&statuses(&out), "repository"), "warning", "{out}");
}

/// What the runtime would have warned about (a keyring that would not answer) is reported, on
/// the account check, with the warning's own fix; a warning a check already states is not said
/// twice.
#[test]
fn the_runtimes_warnings_are_reported() {
    use crate::runtime::{About, Warned};
    let warned = |about, headline: &str| Warned { about, headline: headline.into(), remedy: None };
    seam::warn(warned(About::Credential, "the keyring did not answer"));
    let (result, out) = run_captured(
        &["doctor", "--json", "name,status,detail,fix"],
        Arc::new(healthy()),
        t::checkout,
    );
    result.unwrap();
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let account = v.as_array().unwrap().iter().find(|c| c["name"] == "account").unwrap();
    assert_eq!(account["status"], "warning", "{out}");
    assert!(account["detail"].as_str().unwrap().contains("keyring"), "{out}");

    let mut checks =
        vec![super::check::Check::ok(super::check::CheckName::Account, "fine; already said")];
    super::online::absorb(&mut checks, &[warned(About::Credential, "already said")]);
    assert_eq!(checks[0].status, super::check::Status::Ok);
    // What the local checks read themselves (`hosts.toml`, the connection) is theirs: never
    // moved onto the account row, whatever it says.
    super::online::absorb(&mut checks, &[warned(About::Local, "hosts.toml can be read by others")]);
    assert_eq!(checks[0].status, super::check::Status::Ok);
    assert!(!checks[0].detail.contains("hosts.toml"));
    // The client's, as it carried on, are reported.
    super::online::absorb(&mut checks, &[warned(About::Client, "http://h redirects to https://h")]);
    assert_eq!(checks[0].status, super::check::Status::Warning);
}

/// Bug this prevents: a login in a locked keyring reported as none, with the advice to make one.
#[test]
fn a_locked_keyring_is_not_taken_for_no_login() {
    use crate::runtime::{About, Warned};
    let fake =
        Arc::new(t::on(t::transport(), "GET", "/api/v1/version", Canned::json(200, VERSION)));
    seam::credential(CredentialState::Locked);
    let headline = "OS keyring is unavailable".to_owned();
    seam::warn(Warned { about: About::Credential, headline, remedy: None });
    let argv = ["doctor", "--json", "name,status,detail,fix"];
    let (result, out) = run_captured(&argv, fake.clone(), t::checkout);
    result.unwrap();
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let account = v.as_array().unwrap().iter().find(|c| c["name"] == "account").unwrap();
    assert_eq!(account["status"], "warning", "{out}");
    let detail = account["detail"].as_str().unwrap();
    assert!(detail.contains("locked") && detail.contains("unlock it"), "{detail}");
    assert_eq!(detail.matches("OS keyring").count(), 1, "{detail}");
    assert!(account["fix"].is_null(), "{out}");
    assert!(t::calls(&fake, "GET", "/api/v1/user").is_empty(), "asked as nobody");
}

/// Every `fix` a failure can have is a command that runs as it stands: complete, quoted, of fjo's
/// own or a program everybody has, and with nothing left to fill in.
#[test]
fn every_remedy_runs_as_it_stands() {
    let listed = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../forgejo-core/src/error/snapshots/\
         forgejo_core__error__render__tests__every_remedy_is_a_complete_command.snap"
    ));
    let remedies: Vec<&str> = listed
        .rsplit_once("---\n")
        .expect("a snapshot has a header")
        .1
        .lines()
        .filter_map(|line| Some(line.split_once(": ")?.1))
        .collect();
    assert!(remedies.len() > 10, "{listed}");
    for command in remedies.iter().flat_map(|fix| fix.split("; ")) {
        let words = crate::output::pager::split_command(command);
        match words[0].as_str() {
            "fjo" => {
                let parsed = crate::cli::command().try_get_matches_from(&words);
                parsed.unwrap_or_else(|e| panic!("{command}: {e}"));
            }
            "chmod" => assert_eq!(words.len(), 3, "{command}"),
            "unset" => assert_eq!(words.len(), 2, "{command}"),
            other => panic!("{other} is no program everybody has: {command}"),
        }
        let filled_in = |w: &String| w.to_uppercase() != *w || !w.contains(char::is_alphabetic);
        let unset = words[0] == "unset";
        assert!(unset || words.iter().all(filled_in), "a placeholder: {command}");
        assert!(!command.contains(['<', '…', '`']), "a placeholder: {command}");
        // It asks nothing a report's reader did not expect to be asked.
        assert!(!command.contains("logout") || command.contains("--yes"), "{command}");
    }
}

/// A token from the environment is not filed under the saved login, so its account being
/// another name is no warning.
#[test]
fn an_environment_tokens_account_is_not_compared_with_the_saved_login() {
    let fake = t::on(t::transport(), "GET", "/api/v1/version", Canned::json(200, VERSION));
    let other = r#"{"id":2,"login":"ci-bot","is_admin":false}"#;
    let fake = t::on(fake, "GET", "/api/v1/user", Canned::json(200, other));
    let fake = Arc::new(t::on(fake, "GET", "/api/v1/repos/o/r", Canned::json(200, REPO)));
    seam::credential(CredentialState::Token {
        source: forgejo_core::error::TokenSource::Env { var: "FJO_TOKEN".into() },
    });
    let (result, out) =
        run_captured(&["doctor", "--json", "name,status"], fake.clone(), t::checkout);
    result.unwrap();
    assert_eq!(status_of(&statuses(&out), "account"), "ok", "{out}");
    // The same account from the keyring is a mismatch worth saying.
    let (_, out) = run_captured(&["doctor", "--json", "name,status"], fake, t::checkout);
    assert_eq!(status_of(&statuses(&out), "account"), "warning", "{out}");
}

/// Bug this prevents: `--login` naming a login the host does not have reported as the instance
/// failing. The account check says so, and the instance is still asked who it is, anonymously.
#[test]
fn an_unknown_login_fails_the_account_and_still_probes_the_instance() {
    let fake =
        Arc::new(t::on(t::transport(), "GET", "/api/v1/version", Canned::json(200, VERSION)));
    let globals = crate::global::GlobalOpts::default();
    let e = forgejo_core::error::Error::new(forgejo_core::error::ErrorKind::UnknownLogin {
        host: "forge.test".into(),
        login: "bob".into(),
        var: None,
        known: vec!["tester".into()],
    });
    seam::install(seam::Seam { transport: fake.clone(), git: t::checkout });
    let [instance, account, repository] = super::online::unbuilt_for_test(&globals, &e);
    seam::clear();
    assert_eq!(instance.status, super::check::Status::Ok, "{instance:?}");
    assert_eq!(account.status, super::check::Status::Failed, "{account:?}");
    assert!(account.fix.unwrap().to_string().contains("auth login"));
    assert_eq!(repository.status, super::check::Status::Skipped);
    assert_eq!(t::calls(&fake, "GET", "/api/v1/version").len(), 1);
}
