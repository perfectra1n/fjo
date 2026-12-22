//! What a repository carries besides its code, against a real Forgejo: the wiki's own git
//! repository, git notes, flags, issue forms, the settings `repo edit` changes, and what stars and
//! watches answer when asked.
//!
//! Most of these are here because the server's answer is not what its specification says: a setting
//! passed over in silence, a 404 that means "no", a note that is refused for its first character.

use std::path::{Path, PathBuf};

use fjo_itest::{Instance, TestRepo, cover, git, instance_or_skip};
use serde_json::{Value, json};

/// A scratch directory that cleans up after itself.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let d = std::env::temp_dir().join(format!("fjo-itest-more-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("a scratch directory");
        Self(d)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `GET /repos/{slug}{rest}`, past the code under test.
fn read(inst: &Instance, slug: &str, rest: &str) -> Value {
    let (code, body) = inst.api("GET", &format!("repos/{slug}{rest}"), None);
    assert_eq!(code, 200, "could not read {slug}{rest}: {body}");
    serde_json::from_str(&body).unwrap_or_else(|e| panic!("{slug}{rest} is not JSON ({e}): {body}"))
}

/// `PATCH /repos/{slug}`, past the code under test.
fn patch(inst: &Instance, slug: &str, settings: &Value) {
    let (code, body) = inst.api("PATCH", &format!("repos/{slug}"), Some(&settings.to_string()));
    assert_eq!(code, 200, "could not change {slug}: {body}");
}

/// The clone is of the wiki, on the branch its pages are read from, and commits pushed from it
/// change the wiki.
#[test]
fn a_wiki_is_cloned_and_a_push_to_it_changes_the_page() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["wiki clone"], hits: ["repoGet"]);
    let repo = TestRepo::create_initialized(inst, "wiki-clone");
    patch(inst, &repo.slug(), &json!({"private": false}));
    let scratch = Scratch::new("wiki-clone");
    let clone = |args: &[&str]| {
        let slug = repo.slug();
        let argv = [&["wiki", "clone", "-R", &slug][..], args].concat();
        inst.fjo_in(scratch.path(), argv)
    };

    // Enabled, and nothing in it: no git repository exists yet.
    clone(&[]).assert_code(5, "cloning a wiki with no pages").assert_says("has no pages");
    assert!(!scratch.path().join(format!("{}.wiki", repo.name)).exists());

    inst.fjo(["wiki", "create", "Home", "-b", "first", "-R", &repo.slug()]).assert_ok("a page");
    clone(&[]).assert_ok("fjo wiki clone");
    let dir = scratch.path().join(format!("{}.wiki", repo.name));
    assert_eq!(std::fs::read_to_string(dir.join("Home.md")).expect("the page"), "first");

    let branch = read(inst, &repo.slug(), "")["wiki_branch"].as_str().unwrap_or("?").to_owned();
    assert_eq!(git(&dir, &["branch", "--show-current"]).trim(), branch);

    // The checkout is the wiki of the repository, for the commands about wikis.
    std::fs::write(dir.join("Home.md"), "second").expect("write the page");
    git(&dir, &["-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-qam", "x"]);
    let url = repo.push_url().replace(".git", ".wiki.git");
    git(&dir, &["push", "-q", &url, &format!("HEAD:{branch}")]);
    let page = inst.fjo_in(&dir, ["wiki", "view", "Home"]);
    page.assert_ok("fjo wiki view in the wiki's clone");
    assert_eq!(page.stdout, "second");

    // Switched off.
    patch(inst, &repo.slug(), &json!({"has_wiki": false}));
    clone(&["again"]).assert_code(5, "a wiki switched off").assert_says("--enable-wiki");
}

/// Every rule `commit note` states about the server: a note replaces the one before it, a text
/// that starts with a dash is kept, and git reads what was written.
#[test]
fn a_note_on_a_commit_is_written_replaced_shown_and_removed() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["commit note view", "commit note set", "commit note remove"],
        hits: ["repoGetNote", "repoSetNote", "repoRemoveNote"]
    );
    let repo = TestRepo::create_initialized(inst, "notes");
    let slug = repo.slug();
    let note = |args: &[&str]| inst.fjo([&["commit", "note"][..], args, &["-R", &slug]].concat());

    note(&["view", "main"]).assert_code(5, "no note yet").assert_says("commit note set main");
    note(&["remove", "main", "--yes"]).assert_code(5, "no note to remove");
    note(&["view", "nope"]).assert_code(5, "no such commit").assert_says("nope");

    note(&["set", "main", "-m", "first"]).assert_ok("commit note set");
    let shown = note(&["view", "main"]);
    shown.assert_ok("commit note view");
    assert_eq!(shown.stdout, "first\n");

    let list = "- one\n- two\n\n# not a comment";
    let set = note(&["set", "main", &format!("--message={list}"), "--json", "message,commit"]);
    set.assert_ok("a note that starts with a dash, over the first");
    assert_eq!(set.json()["message"].as_str().map(str::trim_end), Some(list));
    let shown = note(&["view", "main"]);
    assert_eq!(shown.assert_ok("the second note").stdout.trim_end(), list);

    // What git reads.
    let scratch = Scratch::new("notes");
    let dir = scratch.path().join("clone");
    repo.clone_to(&dir);
    git(&dir, &["fetch", "-q", "origin", "refs/notes/commits:refs/notes/commits"]);
    assert_eq!(git(&dir, &["notes", "show", "HEAD"]).trim_end(), list);

    note(&["remove", "main", "--yes"]).assert_ok("commit note remove");
    note(&["view", "main"]).assert_code(5, "the note is gone");
}

/// The server keeps the flags as each verb says, one name at most once, and shows them to nobody
/// but a site administrator.
#[test]
fn flags_are_added_removed_replaced_and_cleared() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["repo flag list", "repo flag add", "repo flag remove", "repo flag set", "repo flag clear"],
        hits: ["repoListFlags", "repoAddFlag", "repoDeleteFlag", "repoReplaceAllFlags", "repoDeleteAllFlags"]
    );
    let repo = TestRepo::create_initialized(inst, "flags");
    patch(inst, &repo.slug(), &json!({"private": false}));
    let slug = repo.slug();
    let flag = |args: &[&str]| inst.fjo([&["repo", "flag"][..], args, &["-R", &slug]].concat());
    let is = |want: Value| assert_eq!(read(inst, &slug, "/flags"), want);

    flag(&["add", "a b", "one", "one"]).assert_ok("repo flag add");
    is(json!(["a b", "one"]));
    let set = flag(&["set", "two", "three", "two", "--jq", "[.[].name]"]);
    set.assert_ok("a name given twice, which the server fails on");
    assert_eq!(set.json(), json!(["three", "two"]));
    flag(&["remove", "nope"]).assert_code(5, "no such flag").assert_says("three, two");
    flag(&["remove", "two"]).assert_ok("repo flag remove");
    is(json!(["three"]));
    flag(&["clear"]).assert_code(2, "clear without --yes");
    flag(&["clear", "--yes"]).assert_ok("repo flag clear");
    is(json!([]));
    flag(&["list"]).assert_ok("repo flag list");

    let user = inst.scoped_user("flags", &["read:repository"]).expect("a second account");
    let seen = inst.fjo_as(&user.token, ["repo", "flag", "list", "-R", &slug]);
    assert!(!seen.ok(), "flags shown to {}: {}", user.name, seen.stdout);
}

/// A converted mirror keeps its commits, and the server has nothing left to fetch.
#[test]
fn a_mirror_is_converted_into_an_ordinary_repository() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["repo convert"], hits: ["repoConvert"]);
    let source = TestRepo::create_initialized(inst, "convert-src");
    patch(inst, &source.slug(), &json!({"private": false}));
    let mirror = mirror_of(inst, &source, "convert");
    let slug = mirror.slug.clone();

    inst.fjo(["repo", "convert", &source.slug(), "--yes"]).assert_code(2, "not a mirror");
    inst.fjo(["repo", "convert", &slug]).assert_code(2, "no --yes").assert_says(&source.slug());
    assert_eq!(read(inst, &slug, "")["mirror"], json!(true));
    let converted = inst.fjo(["repo", "convert", &slug, "--yes", "--json", "mirror"]);
    converted.assert_ok("repo convert");
    assert_eq!(converted.json(), json!({"mirror": false}));
    let after = read(inst, &slug, "");
    assert_eq!(after["mirror"], json!(false));
    assert_eq!(after["empty"], json!(false));
}

/// Each setting `repo edit` takes for a unit or a mirror, read back from the server: none is taken
/// for one that was passed over, and those not named stay as they were.
#[test]
fn the_settings_of_the_units_are_changed_one_at_a_time() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["repo edit"], hits: ["repoEdit", "repoGet"]);
    let repo = TestRepo::create_initialized(inst, "settings");
    patch(inst, &repo.slug(), &json!({"private": false}));
    let slug = repo.slug();
    let edit = |slug: &str, args: &[&str]| inst.fjo([&["repo", "edit", slug], args].concat());

    for (argv, pointer, want) in [
        (&["--disable-packages"][..], "/has_packages", json!(false)),
        (&["--enable-packages"], "/has_packages", json!(true)),
        (&["--default-update-style", "rebase"], "/default_update_style", json!("rebase")),
        (&["--default-update-style", "merge"], "/default_update_style", json!("merge")),
        (&["--disallow-rebase-update"], "/allow_rebase_update", json!(false)),
        (&["--default-allow-maintainer-edit"], "/default_allow_maintainer_edit", json!(true)),
        (&["--ignore-whitespace-conflicts"], "/ignore_whitespace_conflicts", json!(true)),
        (&["--globally-editable-wiki"], "/globally_editable_wiki", json!(true)),
        (&["--no-globally-editable-wiki"], "/globally_editable_wiki", json!(false)),
        (
            &["--no-restrict-time-tracking"],
            "/internal_tracker",
            json!({
                "enable_time_tracker": true, "allow_only_contributors_to_track_time": false,
                "enable_issue_dependencies": true,
            }),
        ),
        (
            &["--disable-dependencies", "--disable-time-tracking"],
            "/internal_tracker",
            json!({
                "enable_time_tracker": false, "allow_only_contributors_to_track_time": false,
                "enable_issue_dependencies": false,
            }),
        ),
        (
            &[
                "--external-tracker",
                "https://bugs.example.org",
                "--external-tracker-style",
                "numeric",
            ],
            "/external_tracker/external_tracker_url",
            json!("https://bugs.example.org"),
        ),
        (
            &["--external-tracker-format", "https://bugs.example.org/{index}"],
            "/external_tracker",
            json!({
                "external_tracker_url": "https://bugs.example.org",
                "external_tracker_format": "https://bugs.example.org/{index}",
                "external_tracker_style": "numeric", "external_tracker_regexp_pattern": "",
            }),
        ),
        (&["--enable-issues"], "/external_tracker", Value::Null),
        (
            &["--external-wiki", "https://wiki.example.org"],
            "/external_wiki/external_wiki_url",
            json!("https://wiki.example.org"),
        ),
        (&["--enable-wiki"], "/external_wiki", Value::Null),
    ] {
        edit(&slug, argv).assert_ok(&argv.join(" "));
        let after = read(inst, &slug, "");
        assert_eq!(after.pointer(pointer).unwrap_or(&Value::Null), &want, "{argv:?}: {after}");
    }
    let run = edit(&slug, &["--external-tracker", "nonsense", "--description", "kept"]);
    run.assert_code(1, "an address that is none").assert_says("changed already");
    assert_eq!(read(inst, &slug, "")["description"], json!("kept"));

    edit(&slug, &["--mirror-interval", "8h"]).assert_code(2, "not a mirror");
    let mirror = mirror_of(inst, &repo, "settings-mirror");
    edit(&mirror.slug, &["--mirror-interval", "90m", "--mirror-prune"]).assert_ok("a mirror");
    assert_eq!(read(inst, &mirror.slug, "")["mirror_interval"], json!("1h30m0s"));
}

/// Forgejo points the HEAD of the repository itself at the new name of the wiki's branch. The
/// command asks before it does, and what it says to do afterwards puts the HEAD back.
#[test]
fn a_renamed_wiki_branch_and_the_way_back_for_the_head() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["repo edit"], hits: ["repoEdit", "repoGet"]);
    let repo = TestRepo::create_initialized(inst, "wiki-branch");
    let slug = repo.slug();
    let edit = |args: &[&str]| inst.fjo([&["repo", "edit", &slug], args].concat());
    let scratch = Scratch::new("wiki-branch");
    let head = || {
        let url = repo.push_url();
        git(scratch.path(), &["ls-remote", "--symref", &url, "HEAD"])
    };

    inst.fjo(["wiki", "create", "Home", "-b", "x", "-R", &slug]).assert_ok("a page");
    assert!(head().contains("refs/heads/main"), "{}", head());
    edit(&["--wiki-branch", "pages"]).assert_code(2, "no --yes").assert_says("HEAD");
    let run = edit(&["--wiki-branch", "pages", "--yes"]);
    run.assert_ok("--wiki-branch").assert_says("--default-branch main");
    assert_eq!(read(inst, &slug, "")["wiki_branch"], json!("pages"));
    assert_eq!(inst.fjo(["wiki", "view", "Home", "-R", &slug]).assert_ok("the page").stdout, "x");
    assert!(!head().contains("refs/heads/main"), "the server no longer moves it: {}", head());

    inst.fjo(["branch", "create", "other", "-R", &slug]).assert_ok("another branch");
    edit(&["--default-branch", "other"]).assert_ok("another default branch");
    edit(&["--default-branch", "main"]).assert_ok("the default branch again");
    assert!(head().contains("refs/heads/main"), "{}", head());
}

/// A form with one of everything: fields shown on one side only, a hidden label, a fence, a list,
/// a number and a pattern.
const FORM: &str = r#"
name: Crash
about: It fell over
title: "crash: "
labels: [no-such-label]
body:
  - type: markdown
    attributes:
      value: Thanks for writing this.
  - type: markdown
    id: head
    attributes:
      value: Filed with the form.
    visible: [content]
  - type: textarea
    id: log
    attributes:
      label: Log
      description: "Read this --> first"
      placeholder: "error: no"
      render: bash
    validations:
      required: true
  - type: textarea
    id: more
    attributes:
      label: Anything else
  - type: input
    id: version
    attributes:
      label: Version
      hide_label: true
    validations:
      required: true
      regex: "v[0-9.]+"
  - type: dropdown
    id: os
    attributes:
      label: Systems
      multiple: true
      options: [Linux, macOS, "a, b"]
  - type: dropdown
    id: where
    attributes:
      label: Where
      multiple: true
      list: true
      options: [Here, There]
  - type: dropdown
    id: size
    attributes:
      label: Size
      default: 1
      options: [Small, Large]
  - type: checkboxes
    id: agree
    attributes:
      label: Before you send it
      options:
        - label: I looked for it
          required: true
        - label: I will fix it
        - label: Seen on the form only
          visible: [form]
        - label: Seen in the issue only
          visible: [content]
"#;

/// The issue made of a form is the one the web page makes of the same answers, to the byte
/// where they are sent with the same line ends.
#[test]
fn a_form_filled_in_makes_the_issue_the_page_makes() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["issue template list", "issue template view", "issue create"],
        hits: ["repoGetIssueTemplates", "repoGetIssueConfig", "repoValidateIssueConfig", "issueCreateIssue"]
    );
    let repo = TestRepo::create_initialized(inst, "forms");
    let slug = repo.slug();
    let scratch = Scratch::new("forms");
    let dir = scratch.path().join("clone");
    repo.clone_to(&dir);
    let dot = dir.join(".forgejo/ISSUE_TEMPLATE");
    std::fs::create_dir_all(&dot).expect("a directory");
    let config = "blank_issues_enabled: false\ncontact_links:\n  - name: Chat\n    about: Ask here\n    \
                  url: https://chat.example.org\n";
    for (name, text) in [
        ("config.yaml", config),
        ("idea.md", "---\nname: Idea\nabout: One\n---\nWhat is it?\n"),
        ("broken.yaml", "name: Broken\nbody: []\n"),
        ("crash.yaml", FORM),
    ] {
        std::fs::write(dot.join(name), text).expect("write a template");
    }
    git(&dir, &["add", "-A"]);
    git(&dir, &["-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-qm", "x"]);
    git(&dir, &["push", "-q", &repo.push_url(), "HEAD:main"]);

    let fjo = |args: &[&str]| inst.fjo_in(scratch.path(), [args, &["-R", &slug]].concat());
    let listed = fjo(&["issue", "template", "list", "--jq", ".[].name"]);
    listed.assert_ok("issue template list").assert_says("Chat: Ask here");
    listed.assert_says("no issue without a template");
    assert_eq!(listed.stdout, "Crash\nIdea\n");
    assert_eq!(fjo(&["issue", "template", "view", "idea"]).stdout, "What is it?\n");
    let blank = fjo(&["issue", "template", "view", "crash.yaml"]);
    blank.assert_ok("issue template view");

    fjo(&["issue", "create", "--title", "x", "-T", "Crash"])
        .assert_code(2, "a form with nobody to ask")
        .assert_says("issue template view");
    let file = scratch.path().join("form.md");
    let create = |text: &str| {
        std::fs::write(&file, text).expect("write the form");
        fjo(&["issue", "create", "--title", "x", "-T", "Crash", "-F", "form.md", "--json", "body"])
    };
    create(&blank.stdout)
        .assert_code(2, "an empty form")
        .assert_says("\"Log\" has to be filled in");

    let log = "$ run\n```\nit fell over\n```";
    let mut filled = blank.stdout.clone();
    for (from, to) in [
        ("For example: error: no\n-->\n", format!("For example: error: no\n-->\n{log}\n")),
        ("matching v[0-9.]+) -->\n", "matching v[0-9.]+) -->\nv1.2\n".to_owned()),
        ("- [ ] Linux", "- [x] Linux".to_owned()),
        ("- [ ] a, b", "- [x] a, b".to_owned()),
        ("- [ ] There", "- [x] There".to_owned()),
        ("- [ ] I looked", "- [x] I looked".to_owned()),
        ("- [ ] Seen on", "- [x] Seen on".to_owned()),
    ] {
        assert!(filled.contains(from), "{from:?} is not in {filled}");
        filled = filled.replacen(from, &to, 1);
    }
    let made = create(&filled);
    made.assert_ok("issue create -T").assert_says("no-such-label");
    let made = made.json()["body"].as_str().expect("a body").to_owned();

    let config = Scratch::new("forms-config");
    if !inst.sign_in_to_the_web(config.path()) {
        return;
    }
    let mut page = vec!["web".to_owned(), "POST".to_owned(), format!("{slug}/issues/new")];
    for (name, value) in [
        ("title", "from the page"),
        ("template-file", ".forgejo/ISSUE_TEMPLATE/crash.yaml"),
        ("form-field-log", log),
        ("form-field-more", ""),
        ("form-field-version", "v1.2"),
        ("form-field-os", "0,2"),
        ("form-field-where", "1"),
        ("form-field-size", "1"),
        ("form-field-agree-0", "on"),
        ("form-field-agree-2", "on"),
    ] {
        page.extend(["-f".to_owned(), format!("{name}={value}")]);
    }
    let at = config.path().to_string_lossy();
    let env = [("FJO_CONFIG_DIR", &*at), ("FJO_CREDENTIAL_STORE", "file")];
    let said = inst.fjo_env(scratch.path(), &env, &page).stdout;
    let issues = read(inst, &slug, "/issues?state=all");
    let by_page = issues
        .as_array()
        .and_then(|all| all.iter().find(|i| i["title"] == "from the page"))
        .unwrap_or_else(|| panic!("the page made no issue: {said}"));
    assert_eq!(by_page["body"], json!(made));
}

/// A pull mirror, deleted with the test that made it.
struct Mirror<'a> {
    inst: &'a Instance,
    slug: String,
}

impl Drop for Mirror<'_> {
    fn drop(&mut self) {
        let _ = self.inst.api("DELETE", &format!("repos/{}", self.slug), None);
    }
}

/// A pull mirror of `source`, which must be public.
fn mirror_of<'a>(inst: &'a Instance, source: &TestRepo<'_>, prefix: &str) -> Mirror<'a> {
    let name = inst.unique_repo_name(prefix);
    let from = format!("{}/{}.git", inst.internal_url(), source.slug());
    let body = json!({
        "clone_addr": from, "repo_name": name, "mirror": true, "service": "git", "private": true
    });
    let (code, said) = inst.api("POST", "repos/migrate", Some(&body.to_string()));
    assert!((200..300).contains(&code), "could not mirror {from}: {code} {said}");
    Mirror { inst, slug: format!("{}/{name}", inst.user) }
}

/// The three answers of `--check` against the server's two: yes, no, and no such repository.
#[test]
fn a_star_and_a_watch_are_asked_about_and_listed() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["user star", "user unstar", "user watch", "user unwatch", "user watches"],
        hits: ["userCurrentCheckStarring", "userCurrentCheckSubscription", "userCurrentListSubscriptions", "userListSubscriptions"]
    );
    let repo = TestRepo::create_initialized(inst, "marks");
    let slug = repo.slug();
    for (on, off, state) in [("star", "unstar", "starred"), ("watch", "unwatch", "watched")] {
        let user = |verb: &str| inst.fjo(["user", verb, &slug]);
        let check = || inst.fjo(["user", on, "--check", &slug]);
        user(on).assert_ok(on);
        assert_eq!(check().assert_ok("yes").stdout, format!("{slug} is {state}\n"));
        if on == "watch" {
            for whose in [&["user", "watches"][..], &["user", "watches", &inst.user]] {
                let listed = inst.fjo([whose, &["--jq", ".[].full_name"]].concat());
                listed.assert_ok("user watches");
                assert!(listed.stdout.lines().any(|l| l == slug), "{}", listed.stdout);
            }
        }
        user(off).assert_ok(off);
        let no = check();
        no.assert_code(1, "no");
        assert_eq!((no.stdout, no.stderr), (format!("{slug} is not {state}\n"), String::new()));
        let missing = format!("{}/not-there", inst.user);
        inst.fjo(["user", on, "--check", &missing]).assert_code(5, "no such repository");
    }
}
