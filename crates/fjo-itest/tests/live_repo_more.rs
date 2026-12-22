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
