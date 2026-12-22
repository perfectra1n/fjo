//! What an account and an organization say about themselves, changed by the commands made for it:
//! avatars, the profile, email addresses, an administrator's view of another account's addresses
//! and tokens, and an organization's name.
//!
//! Every test makes the accounts it changes: the shared administrator is what the other suites
//! run as, and its profile, addresses and avatar are theirs to rely on.

use fjo_itest::{Instance, Run, cover, git, instance_or_skip};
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

/// The new name answers, the old one leads to it (for git over HTTP too, which is what the help
/// says), and the checkout made under the old name is told what to change.
#[test]
fn an_organization_is_renamed_and_its_checkout_is_told() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["org rename"]);
    let old = inst.unique_repo_name("rename-old");
    let new = inst.unique_repo_name("rename-new");
    let post = |path: &str, body: String| {
        let (code, answer) = inst.api("POST", path, Some(&body));
        assert_eq!(code, 201, "POST {path}: {answer}");
    };
    post("orgs", format!(r#"{{"username":"{old}"}}"#));
    post(&format!("orgs/{old}/repos"), r#"{"name":"r","auto_init":true}"#.to_owned());

    let dir = tempfile::tempdir().expect("a scratch directory");
    let cwd = dir.path();
    let address = format!("{}/{old}/r.git", inst.base_url);
    git(cwd, &["init", "-q"]);
    git(cwd, &["remote", "add", "origin", &address]);
    git(cwd, &["config", "remote.origin.fjo-resolved", &format!("{old}/r")]);

    inst.fjo_in(cwd, ["org", "rename", &old, &new])
        .assert_code(2, "org rename without --yes")
        .assert_says("its 1 repository");
    inst.fjo_in(cwd, ["org", "rename", &old, "admin", "--yes"]).assert_code(1, "a reserved name");
    let renamed = inst.fjo_in(cwd, ["org", "rename", &old, &new, "--yes"]);
    renamed.assert_ok("org rename");
    renamed
        .assert_says(&format!("`git remote set-url origin {}/{new}/r.git`", inst.base_url))
        .assert_says(&format!("fjo repo set-default {new}/r"));

    let (code, body) = inst.api("GET", &format!("orgs/{new}"), None);
    assert_eq!(code, 200, "{body}");
    git(cwd, &["ls-remote", &address]);
    // Its former name leads to it, and it has the new one already.
    inst.fjo(["org", "rename", &old, &new, "--yes"]).assert_code(2, "a rename to its own name");

    let _ = inst.api("DELETE", &format!("repos/{new}/r"), None);
    let _ = inst.api("DELETE", &format!("orgs/{new}"), None);
}

/// Each setting is read back from the server, and a theme it does not have is an error although
/// Forgejo's answer to the edit repeats it.
#[test]
fn the_profile_changes_where_it_was_named_and_nowhere_else() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["user edit"]);
    let user = inst.scoped_user("profile", &["write:user"]).expect("an account of its own");
    let edit = |flags: &[&str]| inst.fjo_as(&user.token, [&["user", "edit"], flags].concat());
    let now = || read(inst, &user.token, "user/settings");
    let before = now();

    edit(&[
        "--full-name",
        "Ada Lovelace",
        "-d",
        "Engines",
        "--website",
        "https://example.org/ada",
        "--location",
        "London",
        "--pronouns",
        "she/her",
        "--language",
        "de-DE",
        "--theme",
        "forgejo-dark",
        "--diff-view",
        "split",
        "--hide-email",
        "--hide-pronouns",
        "--hide-activity",
        "--no-repo-unit-hints",
    ])
    .assert_ok("user edit of everything");
    assert_eq!(
        now(),
        serde_json::json!({
            "full_name": "Ada Lovelace", "description": "Engines",
            "website": "https://example.org/ada", "location": "London", "pronouns": "she/her",
            "language": "de-DE", "theme": "forgejo-dark", "diff_view_style": "split",
            "hide_email": true, "hide_pronouns": true, "hide_activity": true,
            "enable_repo_unit_hints": false,
        })
    );

    edit(&["--website", "", "--no-hide-email", "--theme", ""]).assert_ok("user edit that clears");
    let cleared = now();
    assert_eq!(cleared["website"], "");
    assert_eq!(cleared["hide_email"], false);
    assert_eq!(cleared["theme"], before["theme"], "an empty theme is the default one");
    assert_eq!(cleared["full_name"], "Ada Lovelace");

    edit(&["--theme", "no-such-theme", "--location", "Rome"])
        .assert_code(1, "user edit with an unknown theme")
        .assert_says("no-such-theme");
    assert_eq!(now()["location"], "Rome");
    edit(&["--website", "not a url"]).assert_code(1, "user edit with a bad website");
}

/// Adding, listing and deleting, as the account itself and as an administrator, and the three
/// deletions Forgejo answers in a way that would mislead.
#[test]
fn addresses_are_added_listed_and_deleted_by_their_owner_and_by_an_administrator() {
    let inst = instance_or_skip!();
    cover!(porcelain: [
        "user email list", "user email add", "user email delete",
        "admin user email list", "admin user email delete",
    ]);
    let user = inst.scoped_user("addresses", &["write:user"]).expect("an account of its own");
    let name = &user.name;
    let own = |words: &[&str]| inst.fjo_as(&user.token, [&["user", "email"], words].concat());
    let listed = || {
        let all = read(inst, &user.token, "user/emails");
        let all = all.as_array().expect("a list").iter();
        let mut all: Vec<String> =
            all.map(|e| e["email"].as_str().unwrap_or_default().to_owned()).collect();
        all.sort();
        all
    };
    let primary = format!("{name}@example.invalid");
    let [one, two, three] =
        ["One", "two", "three"].map(|which| format!("{which}-{name}@example.invalid"));

    own(&["add", &one, &two, &three]).assert_ok("user email add");
    let mut all = vec![primary.clone(), one.clone(), two.clone(), three.clone()];
    all.sort();
    assert_eq!(listed(), all);
    own(&["add", &two]).assert_code(1, "an address that is taken").assert_says("has been used");
    let shown = own(&["list", "--json", "email,primary"]);
    shown.assert_ok("user email list");
    let shown = shown.json();
    assert_eq!(shown.as_array().map(Vec::len), Some(4), "{shown}");

    // Found whatever the case, as Forgejo finds it.
    own(&["delete", &one.to_uppercase(), "--yes"]).assert_ok("user email delete");
    assert!(!listed().contains(&one));
    own(&["delete", &two, &one, "--yes"]).assert_code(2, "an address that is not there");
    own(&["delete", &two, &primary, "--yes"]).assert_code(2, "the primary address");
    assert!(listed().contains(&two), "a refused deletion deleted the address before it");

    let admin = |words: &[&str]| inst.fjo([&["admin", "user", "email"], words].concat());
    admin(&["list", name]).assert_ok("admin user email list").assert_says(&three);
    admin(&["delete", name, &two, "--yes"]).assert_ok("admin user email delete");
    admin(&["delete", name, &primary, "--yes"])
        .assert_code(2, "the primary address")
        .assert_says(&format!("fjo admin user edit {name}"));
    // What that hint says: the new one becomes primary and the old one can go.
    inst.fjo(["admin", "user", "edit", name, "--email", &three]).assert_ok("admin user edit");
    admin(&["delete", name, &primary, "--yes"]).assert_ok("admin user email delete");
    assert_eq!(listed(), std::slice::from_ref(&three));

    // An administrator adds a second address through the owner's command.
    let sudo = |words: &[&str]| inst.fjo([&["user", "email"], words, &["--sudo", name]].concat());
    sudo(&["add", &one]).assert_ok("user email add --sudo");
    let mut both = vec![one.clone(), three.clone()];
    both.sort();
    assert_eq!(listed(), both);
    sudo(&["delete", &three, "--yes"])
        .assert_code(2, "the primary address of another account")
        .assert_says(&format!("fjo admin user edit {name}"));
    sudo(&["delete", &one, "--yes"]).assert_ok("user email delete --sudo");
    assert_eq!(listed(), [three]);
}

/// The value works, is printed once and only on stdout, and a token named like another one's id
/// is not mistaken for it.
#[test]
fn an_administrator_makes_and_deletes_the_tokens_of_an_account() {
    let inst = instance_or_skip!();
    cover!(porcelain: [
        "admin user token list", "admin user token create", "admin user token delete",
    ]);
    let user = inst.scoped_user("tokened", &["read:user"]).expect("an account of its own");
    let name = &user.name;
    let token = |words: &[&str]| inst.fjo([&["admin", "user", "token"], words].concat());

    let made =
        token(&["create", name, "deploy", "--scope", "read:user", "--debug", "--jq", ".sha1"]);
    made.assert_ok("admin user token create");
    let value = made.stdout.trim().to_owned();
    assert!(!made.stderr.contains(&value), "{}", made.stderr);
    assert_eq!(read(inst, &value, "user")["login"], name.as_str());
    token(&["create", name, "deploy", "--scope", "read:user"])
        .assert_code(1, "a name that is taken");
    token(&["create", name, "x", "--scope", "read:nothing"]).assert_code(1, "a scope that is none");

    let ids = |named: &str| {
        let list = token(&["list", name, "--json", "id,name"]);
        list.assert_ok("admin user token list");
        let all = list.json();
        let all = all.as_array().expect("a list").clone();
        all.iter().filter(|t| t["name"] == named).map(|t| t["id"].to_string()).collect::<Vec<_>>()
    };
    // A former login leads to the account.
    let renamed = format!("{name}-now");
    inst.fjo(["admin", "user", "rename", name, &renamed, "--yes"]).assert_ok("admin user rename");
    token(&["create", name, "late", "--scope", "read:user"]).assert_ok("create for a former login");
    assert_eq!(ids("late").len(), 1);
    inst.fjo(["admin", "user", "rename", &renamed, name, "--yes"]).assert_ok("and back");

    let deploy = ids("deploy")[0].clone();
    token(&["create", name, &deploy, "--scope", "read:user"]).assert_ok("a name of digits");
    token(&["delete", name, "DEPLOY", "--yes"])
        .assert_code(2, "a name in another case")
        .assert_says("did you mean \"deploy\"?");
    token(&["delete", name, &deploy, "--yes"]).assert_ok("admin user token delete by name");
    assert_eq!(
        ids("deploy"),
        std::slice::from_ref(&deploy),
        "the token with that id was deleted instead"
    );
    assert!(ids(&deploy).is_empty());
    token(&["delete", name, "--id", &deploy, "--yes"]).assert_ok("admin user token delete --id");
    assert!(ids("deploy").is_empty());
    let (code, _) = inst.api_as(&value, "GET", "user", None);
    assert_eq!(code, 401, "the deleted token still works");
}
