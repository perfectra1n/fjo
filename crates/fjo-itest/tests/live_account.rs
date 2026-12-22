//! What an account and an organization say about themselves, changed by the commands made for it:
//! avatars, the profile, email addresses, an administrator's view of another account's addresses
//! and tokens, and an organization's name.
//!
//! Every test makes the accounts it changes: the shared administrator is what the other suites
//! run as, and its profile, addresses and avatar are theirs to rely on.

use fjo_itest::{Instance, Run, TestRepo, cover, instance_or_skip};
use serde_json::Value;

/// A 1x1 transparent PNG, as base64.
const PIXEL: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

/// A direct API call that must answer with JSON.
fn read(inst: &Instance, token: &str, path: &str) -> Value {
    let (code, body) = inst.api_as(token, "GET", path, None);
    assert_eq!(code, 200, "GET {path}: {body}");
    serde_json::from_str(&body).unwrap_or_else(|e| panic!("GET {path}: {e}: {body}"))
}

fn both(run: &Run) -> String {
    format!("{}{}", run.stdout, run.stderr)
}

/// Forgejo answers `204` to an avatar with no body, so `avatar_url` is what shows that the image
/// arrived as one, for each of the three things that have an avatar.
#[test]
fn an_avatar_is_set_from_a_file_and_removed_for_a_repository_an_organization_and_a_user() {
    let inst = instance_or_skip!();
    cover!(porcelain: [
        "repo avatar set", "repo avatar remove",
        "org avatar set", "org avatar remove",
        "user avatar set", "user avatar remove",
    ]);
    let user = inst.scoped_user("avatars", &["all"]).expect("an account of its own");
    let org = inst.unique_repo_name("avatars-org");
    let made = |path: &str, body: String| {
        let (code, answer) = inst.api_as(&user.token, "POST", path, Some(&body));
        assert_eq!(code, 201, "POST {path}: {answer}");
    };
    made("orgs", format!(r#"{{"username":"{org}"}}"#));
    made("user/repos", r#"{"name":"pictured"}"#.to_owned());
    let slug = format!("{}/pictured", user.name);

    let dir = tempfile::tempdir().expect("a scratch directory");
    let write = |name: &str, bytes: &[u8]| {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).expect("a fixture");
        path.display().to_string()
    };
    let pixel = forgejo_core::http::base64::decode(PIXEL).expect("the fixture is base64");
    let good = write("pixel.png", &pixel);
    // The signature of a PNG and nothing Forgejo can read after it.
    let damaged = write("damaged.png", &pixel[..12]);

    let owners: [(&[&str], &[&str], String); 3] = [
        (&["repo", "avatar"], &["-R", &slug], format!("repos/{slug}")),
        (&["org", "avatar"], &[&org], format!("orgs/{org}")),
        (&["user", "avatar"], &[], "user".to_owned()),
    ];
    for (group, whose, at) in owners {
        let url = || read(inst, &user.token, &at)["avatar_url"].as_str().unwrap_or("").to_owned();
        let before = url();
        let set = |file: &str, more: &[&str]| {
            let argv = [group, &["set"], whose, &[file], more].concat();
            inst.fjo_as(&user.token, argv)
        };
        let dry = set(&good, &["--dry-run"]);
        assert!(!both(&dry).contains(PIXEL), "{}", both(&dry));
        assert_eq!(url(), before, "a dry run changed {at}");

        let debugged = set(&good, &["--debug"]);
        debugged.assert_ok("avatar set");
        assert!(!both(&debugged).contains(PIXEL), "{}", both(&debugged));
        let uploaded = url();
        assert_ne!(uploaded, before, "{at}");

        let refused = set(&damaged, &[]);
        refused.assert_code(7, "avatar set of a damaged image").assert_says("does not say why");
        assert_eq!(url(), uploaded, "a refused image replaced the one of {at}");

        let argv = [group, &["remove"], whose, &["--yes"]].concat();
        inst.fjo_as(&user.token, &argv).assert_ok("avatar remove");
        assert_eq!(url(), before, "{at}");
        // Forgejo says the same when there is none left.
        inst.fjo_as(&user.token, &argv).assert_ok("avatar remove, of none");
    }
    let _ = inst.api("DELETE", &format!("orgs/{org}"), None);
}
