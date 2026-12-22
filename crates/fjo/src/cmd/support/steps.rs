//! What a command that sends more than one write has done by the time one of them fails.

use forgejo_core::dry_run::shell_word;
use forgejo_core::error::render::Carried;
use forgejo_core::error::{Error, ErrorKind, Result, StepFailure};

/// The steps of one command that have gone through, for the error of the step that does not.
///
/// The first write's error is the command's own: nothing was changed. After it, an error on its
/// own (`HTTP 403`, exit 4) reads as though nothing was, and running the command again repeats
/// what went through: a second comment, a second release.
#[derive(Debug, Default)]
pub struct Steps {
    done: Vec<String>,
}

impl Steps {
    /// `step` went through: a whole clause (`#5 was closed`), since the first one is the
    /// headline of what fails after it.
    pub fn done(&mut self, step: impl Into<String>) {
        self.done.push(step.into());
    }

    /// Take back a `step` that turned out not to have happened after all.
    pub fn not_done(&mut self, step: &str) {
        self.done.retain(|s| s != step);
    }

    /// Whether `step` was done.
    pub fn did(&self, step: &str) -> bool {
        self.done.iter().any(|s| s == step)
    }

    /// Whether [`Steps::failed`] reports the steps done, rather than `e` alone: asked first by a
    /// caller whose `retry` is more than words (a body saved in a file).
    pub fn reports(&self, e: &Error) -> bool {
        !self.done.is_empty() && !forgejo_core::dry_run::withheld(e)
    }

    /// The error of the command that ends because `step` (`close #5`) failed with `e`. `retry`
    /// is what does the rest, without any step already done; with none, the report says that
    /// running the command again would repeat them.
    ///
    /// `e` itself when nothing was done before it, and when a dry run withheld it.
    pub fn failed(
        &self,
        step: impl Into<String>,
        e: Error,
        retry: impl IntoIterator<Item = Carried>,
    ) -> Error {
        let Some((what, done)) = self.done.split_first().filter(|_| self.reports(&e)) else {
            return e;
        };
        let failed = vec![(step.into(), e)];
        Self::partly(what.clone(), done.to_vec(), failed, retry.into_iter().collect())
    }

    /// The error of the command that ends with each of `failed` (`mark thread 4 read`) not done,
    /// for steps that do not need one another. `failed` comes back when nothing was done either:
    /// there is no partial change to report.
    pub fn several(
        &self,
        failed: Vec<(String, Error)>,
        retry: impl IntoIterator<Item = Carried>,
    ) -> std::result::Result<Error, Vec<(String, Error)>> {
        let Some((what, done)) = self.done.split_first() else { return Err(failed) };
        Ok(Self::partly(what.clone(), done.to_vec(), failed, retry.into_iter().collect()))
    }

    fn partly(
        what: String,
        done: Vec<String>,
        failed: Vec<(String, Error)>,
        retry: Vec<Carried>,
    ) -> Error {
        // What each says to do names the instance, as it would have on its own.
        Error::new(ErrorKind::PartlyDone { what, done, failed: failures(failed), retry })
    }
}

/// Steps that failed, as a report lists them.
pub fn failures(failed: Vec<(String, Error)>) -> Vec<(String, StepFailure)> {
    let named = |e: Error| match crate::session::instance() {
        Some(instance) => e.on_instance(instance),
        None => e,
    };
    failed.into_iter().map(|(step, e)| (step, StepFailure::with_remedy(&named(e)))).collect()
}

/// A step taken on this machine: a `git` command, or a command that comes to one.
pub struct Local<'a> {
    /// `add remote origin`.
    pub doing: String,
    /// `remote origin was added`.
    pub done: String,
    /// The command that takes this step on its own.
    pub by: Carried,
    pub act: Box<dyn FnOnce() -> Result<()> + 'a>,
}

/// A step that failed, for a command that went on with those that do not need it.
pub struct Undone {
    /// `make it a template`.
    pub doing: String,
    pub why: Error,
    /// The command that takes the step, and those that need it, on its own. `None` where there
    /// is none.
    pub by: Option<Carried>,
}

impl Steps {
    /// Take the steps of `plan` in order. The first that fails ends the command, with its own
    /// command and those of the steps after it, which need it, as one line to finish with.
    pub fn take(mut self, plan: Vec<Local<'_>>) -> Result<()> {
        let undone = self.attempt(plan);
        self.finish(undone.into_iter().collect())
    }

    /// [`Steps::take`] for a command with other steps besides: the first that fails ends only the
    /// plan, and is given back for [`Steps::finish`].
    pub fn attempt(&mut self, plan: Vec<Local<'_>>) -> Option<Undone> {
        let mut left = plan.into_iter();
        while let Some(Local { doing, done, by, act }) = left.next() {
            if let Err(why) = act() {
                let retry = std::iter::once(by).chain(left.map(|step| step.by));
                return Some(Undone { doing, why, by: Some(Carried::in_turn(retry)) });
            }
            self.done(done);
        }
        None
    }

    /// The command's end: what it did, unless each of `undone` was not, each with its command on
    /// a line of its own.
    pub fn finish(&self, undone: Vec<Undone>) -> Result<()> {
        let retry: Vec<Carried> = undone.iter().filter_map(|u| u.by.clone()).collect();
        let mut failed: Vec<(String, Error)> =
            undone.into_iter().map(|u| (u.doing, u.why)).collect();
        if failed.len() > 1 {
            match self.several(failed, retry) {
                Ok(report) => return Err(report),
                // Nothing was done either: the first failure is the command's own.
                Err(back) => return back.into_iter().next().map_or(Ok(()), |(_, e)| Err(e)),
            }
        }
        failed.pop().map_or(Ok(()), |(step, e)| Err(self.failed(step, e, retry)))
    }
}

/// `git <words>` in `dir`, or in the checkout this command runs in, for a report.
pub fn git(dir: Option<&std::path::Path>, words: &[&str]) -> Carried {
    let dir = crate::session::checkout_path(dir).map(|p| p.into_path_buf());
    let at = dir.map(|d| ["-C".to_owned(), shell_word(&d.to_string_lossy())]);
    let words = words.iter().map(|w| shell_word(w));
    let words: Vec<String> = at.into_iter().flatten().chain(words).collect();
    Carried::Other(format!("git {}", words.join(" ")))
}

/// `fjo api -X PUT` of `item`, one of a repository's parts (`teams`). `None` for a name no path can
/// hold, which no request held either.
pub fn put_by_api(repo: &forgejo_core::types::RepoSlug, part: &str, item: &str) -> Option<Carried> {
    by_api("api -X PUT", repo, part, item)
}

/// [`put_by_api`] with `DELETE`, for what no other command deletes: an asset by its id.
pub fn delete_by_api(
    repo: &forgejo_core::types::RepoSlug,
    part: &str,
    item: &str,
) -> Option<Carried> {
    by_api("api -X DELETE", repo, part, item)
}

fn by_api(
    words: &str,
    repo: &forgejo_core::types::RepoSlug,
    part: &str,
    item: &str,
) -> Option<Carried> {
    use forgejo_core::http::encode::seg;
    let (owner, name) = (seg(&repo.owner).ok()?, seg(&repo.name).ok()?);
    let path = format!("repos/{owner}/{name}/{part}/{}", seg(item).ok()?);
    Some(super::command(words).operand(&path).into())
}

/// `fjo <delete>` (`branch delete`, `tag delete`) of `item` in `repo`, which the command that failed
/// was told to delete already, so it asks no more.
pub fn delete(delete: &str, repo: &forgejo_core::types::RepoSlug, item: &str) -> Carried {
    super::command(delete).operand(item).with_repo(repo).flag("--yes").into()
}

#[cfg(test)]
mod replay;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::context::git::{FakeGit, GitOutput};
    use forgejo_core::error::ErrorKind;
    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;

    use super::{Local, Steps};
    use crate::cmd::support::testing;

    /// The routes of one run: `METHOD path`, the status, and the body.
    type Routes = &'static [(&'static str, u16, &'static str)];

    /// A command, its routes, what it says was done, the step that failed, and the commands it
    /// gives for the rest.
    type Case<'a> = (&'a [&'a str], Routes, &'a [&'a str], &'a str, &'a [&'a str]);

    type Checkout = fn() -> FakeGit;

    /// A status for [`serving`]: the request arrives and its answer does not.
    const LOST: u16 = 0;

    /// A server with `routes`. One given twice answers the first request with the first reply and
    /// those after it with the second.
    fn serving(routes: Routes) -> Arc<FakeTransport> {
        let reply = |(_, status, body): &(&str, u16, &'static str)| {
            let reply = match (status, body.starts_with('<')) {
                (&LOST, _) => Canned::lost(),
                (_, true) => Canned::html(*status, *body),
                (_, false) => Canned::json(*status, *body),
            };
            reply.with_header("link", "<https://forge.test/x?page=1>; rel=\"first\"")
        };
        let fake = routes.iter().fold(testing::transport(), |fake, (route, ..)| {
            let (method, path) = route.split_once(' ').expect("METHOD path");
            let path = match path.strip_prefix('~') {
                Some(web) => format!("/o/r{web}"),
                None => format!("/api/v1/{path}"),
            };
            let replies = routes.iter().filter(|(other, ..)| other == route).map(reply).collect();
            fake.on_sequence(method.parse().expect("a method"), &path, replies)
        });
        Arc::new(fake)
    }

    /// `fjo <argv>` against `routes`, whose last write is refused: the exit code, what the
    /// report says was done and what failed, and the commands it gives to finish with.
    fn stopped(
        argv: &[&str],
        routes: Routes,
        git: Checkout,
    ) -> (i32, Vec<String>, String, Vec<String>) {
        let ran = testing::run_argv(argv, serving(routes), git);
        let Err(e) = ran else { panic!("{argv:?}: the last write fails") };
        let ErrorKind::PartlyDone { what, done, failed, retry } = e.kind() else {
            panic!("{argv:?}: {e:?}")
        };
        let done = std::iter::once(what).chain(done).cloned().collect();
        let retry = retry.iter().map(|c| c.to_string().replace(" --host forge.test", ""));
        (e.exit_code(), done, failed[0].0.clone(), retry.collect())
    }

    const NO: &str = r#"{"message":"not allowed"}"#;
    const ISSUE: &str = r#"{"id":50,"number":5,"title":"T","state":"open","labels":[{"id":1,"name":"bug"},{"id":2,"name":"to do"}]}"#;
    /// [`ISSUE`] once its label `bug` was taken off.
    const NO_BUG: &str =
        r#"{"id":50,"number":5,"title":"T","state":"open","labels":[{"id":2,"name":"to do"}]}"#;
    const LABELS: &str = r#"[{"id":1,"name":"bug","color":"ff0000"},{"id":2,"name":"to do","color":"00ff00"},{"id":3,"name":"new","color":"00ff00"}]"#;
    const PR: &str = r#"{"id":50,"number":5,"title":"T","state":"open","html_url":"https://forge.test/o/r/pulls/5","head":{"ref":"fix/a","sha":"abc","repo":{"full_name":"o/r","name":"r","owner":{"login":"o"}}},"base":{"ref":"main","sha":"def","repo":{"full_name":"o/r","name":"r","owner":{"login":"o"}}}}"#;
    const RELEASE: &str = r#"{"id":7,"tag_name":"v1","html_url":"https://forge.test/o/r/releases/tag/v1","assets":[{"id":1,"name":"Cargo.toml"}]}"#;
    const INTERIM: &str = r#"{"id":2,"name":"fjo-replacing-Cargo.toml"}"#;
    const REPO: &str = r#"{"id":9,"name":"r","full_name":"o/r","html_url":"https://forge.test/o/r","clone_url":"https://forge.test/o/r.git","mirror":true}"#;
    const FORK: &str = r#"{"id":10,"name":"r","full_name":"me/r","html_url":"https://forge.test/me/r","clone_url":"https://forge.test/me/r.git"}"#;
    const THREADS: &str = r#"[{"id":123,"pull_request_review_id":9,"path":"a.rs","position":1},{"id":130,"pull_request_review_id":9,"path":"b.rs","position":4}]"#;
    const REPLY: &str =
        r#"{"id":124,"html_url":"https://forge.test/o/r/pulls/5#issuecomment-124"}"#;
    const JOBS: &str = r#"[{"id":11,"name":"a","status":"failure","attempt":1},{"id":12,"name":"b","status":"failure","attempt":1}]"#;

    const BOARDS: &str = r#"<div class="milestone-list"><li class="milestone-card"><a class="muted tw-break-anywhere" href="/o/r/projects/1">Board</a></li></div>"#;
    const BOARD: &str = r#"<h2 class="tw-mb-0 tw-flex-1 tw-break-anywhere">Board</h2><div class="project-column" data-id="3" data-sorting="0"><p class="project-column-title-label">To do</p></div>"#;

    /// Bug this prevents: a command that sends two writes answering the second one's failure
    /// alone (`HTTP 403`, exit 4), as if nothing had been changed, so that running it again
    /// comments twice or finds its release already there. Each says what was done, and gives a
    /// command for the rest that leaves out what went through.
    #[test]
    fn a_second_write_that_fails_says_what_the_first_one_did() {
        let cases: &[Case] = &[
            (
                &["issue", "close", "5", "-c", "done"],
                &[
                    ("GET repos/o/r/issues/5", 200, ISSUE),
                    ("POST repos/o/r/issues/5/comments", 201, r#"{"id":1}"#),
                    ("PATCH repos/o/r/issues/5", 403, NO),
                ],
                &["the comment was added to #5"],
                "close #5",
                &["fjo issue close 5 -R o/r"],
            ),
            (
                &[
                    "issue",
                    "edit",
                    "5",
                    "--add-label",
                    "new",
                    "--remove-label",
                    "bug",
                    "--remove-label",
                    "to do",
                    "--title",
                    "New one",
                ],
                &[
                    ("GET repos/o/r/issues/5", 200, ISSUE),
                    ("GET repos/o/r/issues/5", 200, NO_BUG),
                    ("GET repos/o/r/labels", 200, LABELS),
                    ("GET orgs/o/labels", 404, NO),
                    ("POST repos/o/r/issues/5/labels", 200, LABELS),
                    ("DELETE repos/o/r/issues/5/labels/bug", 204, ""),
                    ("DELETE repos/o/r/issues/5/labels/to%20do", 403, NO),
                ],
                &["the new labels were added to #5", "label bug was removed"],
                "remove label to do",
                &["fjo issue edit 5 -R o/r --remove-label 'to do' --title 'New one'"],
            ),
            (
                &[
                    "issue",
                    "edit",
                    "5",
                    "--remove-label",
                    "bug",
                    "-b",
                    "one\ntwo",
                    "--add-assignee",
                    "ann",
                ],
                &[
                    ("GET repos/o/r/issues/5", 200, ISSUE),
                    ("GET repos/o/r/issues/5", 200, NO_BUG),
                    ("GET repos/o/r/labels", 200, LABELS),
                    ("GET orgs/o/labels", 404, NO),
                    ("DELETE repos/o/r/issues/5/labels/bug", 204, ""),
                    ("PATCH repos/o/r/issues/5", 403, NO),
                ],
                &["label bug was removed"],
                "make the other changes to #5",
                &["fjo issue edit 5 -R o/r --body-file FILE --add-assignee ann"],
            ),
            (
                &["issue", "pin", "5", "--position", "2"],
                &[
                    ("GET repos/o/r/issues/5", 200, ISSUE),
                    ("GET repos/o/r/issues/pinned", 200, r#"[{"number":4}]"#),
                    ("POST repos/o/r/issues/5/pin", 204, ""),
                    ("PATCH repos/o/r/issues/5/pin/2", 403, NO),
                ],
                &["#5 was pinned"],
                "move the pin to position 2",
                &["fjo issue pin 5 -R o/r --position 2"],
            ),
            (
                &["pr", "close", "5", "-c", "done", "-d"],
                &[
                    ("GET repos/o/r/pulls/5", 200, PR),
                    ("GET repos/o/r/pulls", 200, "[]"),
                    ("POST repos/o/r/issues/5/comments", 201, r#"{"id":1}"#),
                    ("PATCH repos/o/r/pulls/5", 403, NO),
                ],
                &["the comment was added to #5"],
                "close #5",
                &["fjo pr close 5 -R o/r --delete-branch"],
            ),
            (
                &["pr", "close", "5", "-d"],
                &[
                    ("GET repos/o/r/pulls/5", 200, PR),
                    ("GET repos/o/r/pulls", 200, "[]"),
                    ("PATCH repos/o/r/pulls/5", 201, PR),
                    ("GET repos/o/r/branches/fix%2Fa", 200, r#"{"name":"fix/a"}"#),
                    ("DELETE repos/o/r/branches/fix%2Fa", 500, NO),
                ],
                &["#5 was closed"],
                "delete branch fix/a",
                &["fjo branch delete fix/a -R o/r --yes"],
            ),
            // Not known to be free, so it is looked at again.
            (
                &["pr", "close", "5", "-d"],
                &[
                    ("GET repos/o/r/pulls/5", 200, PR),
                    ("GET repos/o/r/pulls", 200, "[]"),
                    ("PATCH repos/o/r/pulls/5", 201, PR),
                    ("GET repos/o/r/branches/fix%2Fa", 500, NO),
                ],
                &["#5 was closed"],
                "delete branch fix/a",
                &["fjo pr close 5 -R o/r --delete-branch"],
            ),
            (
                &[
                    "pr", "create", "-B", "main", "-H", "fix/a", "--title", "T", "-b", "", "-r",
                    "cy", "-r", "bob",
                ],
                &[
                    ("GET user", 200, r#"{"login":"ann"}"#),
                    ("POST repos/o/r/pulls", 201, PR),
                    ("POST repos/o/r/pulls/5/requested_reviewers", 403, NO),
                ],
                &["#5 was opened (https://forge.test/o/r/pulls/5)"],
                "ask cy, bob to review",
                &["fjo pr edit 5 -R o/r --add-reviewer cy --add-reviewer bob"],
            ),
            (
                &["pr", "reply", "5", "--to", "123", "-b", "ok", "--resolve"],
                &[
                    ("GET repos/o/r/pulls/5", 200, PR),
                    (
                        "GET repos/o/r/pulls/5/reviews",
                        200,
                        r#"[{"id":9,"state":"COMMENT","comments_count":2}]"#,
                    ),
                    ("GET repos/o/r/pulls/5/reviews/9/comments", 200, THREADS),
                    ("POST repos/o/r/pulls/5/reviews/9/comments", 201, REPLY),
                    ("POST ~/issues/resolve_conversation", 500, "<p>no</p>"),
                ],
                &["the reply was added (https://forge.test/o/r/pulls/5#issuecomment-124)"],
                "resolve the thread of comment 123",
                &["fjo pr resolve 5 -R o/r --comment 123"],
            ),
            (
                &["release", "delete", "v1", "--cleanup-tag", "--yes"],
                &[
                    ("GET repos/o/r/releases/tags/v1", 200, RELEASE),
                    ("DELETE repos/o/r/releases/7", 204, ""),
                    ("GET repos/o/r/git/refs/tags", 200, "[]"),
                    ("GET repos/o/r/releases", 200, "[]"),
                    ("DELETE repos/o/r/tags/v1", 403, NO),
                ],
                &["release v1 was deleted"],
                "delete the git tag v1",
                &["fjo tag delete v1 -R o/r --yes"],
            ),
            (
                &["release", "create", "v1", "Cargo.toml"],
                &[
                    ("POST repos/o/r/releases", 201, RELEASE),
                    ("POST repos/o/r/releases/7/assets", 403, NO),
                ],
                &["release v1 was created (https://forge.test/o/r/releases/tag/v1)"],
                "upload Cargo.toml",
                &["fjo release upload v1 Cargo.toml -R o/r"],
            ),
            (
                &["release", "upload", "v1", "Cargo.toml", "src/lib.rs", "--clobber"],
                &[
                    ("GET repos/o/r/releases/tags/v1", 200, RELEASE),
                    ("POST repos/o/r/releases/7/assets", 201, INTERIM),
                    ("DELETE repos/o/r/releases/7/assets/1", 403, NO),
                ],
                &["Cargo.toml was uploaded as fjo-replacing-Cargo.toml"],
                "delete the old Cargo.toml",
                &[
                    "fjo api -X DELETE repos/o/r/releases/7/assets/1",
                    "fjo release edit-asset v1 fjo-replacing-Cargo.toml -R o/r --name Cargo.toml",
                    "fjo release upload v1 src/lib.rs -R o/r --clobber",
                ],
            ),
            (
                &["release", "upload", "v1", "Cargo.toml", "--clobber"],
                &[
                    ("GET repos/o/r/releases/tags/v1", 200, RELEASE),
                    ("POST repos/o/r/releases/7/assets", 201, INTERIM),
                    ("DELETE repos/o/r/releases/7/assets/1", 204, ""),
                    ("PATCH repos/o/r/releases/7/assets/2", 403, NO),
                ],
                &[
                    "Cargo.toml was uploaded as fjo-replacing-Cargo.toml",
                    "the old Cargo.toml was deleted",
                ],
                "rename fjo-replacing-Cargo.toml to Cargo.toml",
                &["fjo release edit-asset v1 fjo-replacing-Cargo.toml -R o/r --name Cargo.toml"],
            ),
            (
                &["topic", "add", "aa", "bb", "cc"],
                &[("PUT repos/o/r/topics/aa", 204, ""), ("PUT repos/o/r/topics/bb", 403, NO)],
                &["topic aa was added"],
                "add topic bb",
                &["fjo topic add bb cc -R o/r"],
            ),
            (
                &["mirror", "sync"],
                &[
                    ("GET repos/o/r", 200, REPO),
                    ("GET repos/o/r/push_mirrors", 200, r#"[{"remote_name":"m"}]"#),
                    ("POST repos/o/r/mirror-sync", 200, ""),
                    ("POST repos/o/r/push_mirrors-sync", 403, NO),
                ],
                &["a pull-mirror sync of o/r was queued"],
                "push to the push mirrors",
                &["fjo mirror sync --push -R o/r"],
            ),
            (
                &[
                    "admin",
                    "user",
                    "create",
                    "ann",
                    "--email",
                    "a@example.org",
                    "--password",
                    "x",
                    "--admin",
                ],
                &[
                    ("POST admin/users", 201, r#"{"login":"ann"}"#),
                    ("PATCH admin/users/ann", 403, NO),
                ],
                &["account ann was created"],
                "make it a site administrator",
                &["fjo admin user edit ann --admin"],
            ),
            (
                &["label", "clone", "x/y"],
                &[
                    ("GET repos/x/y/labels", 200, LABELS),
                    ("GET repos/o/r/labels", 200, r#"[{"id":1,"name":"bug","color":"000000"}]"#),
                    ("POST repos/o/r/labels", 403, NO),
                ],
                &[],
                "",
                &[],
            ),
            (
                &["label", "clone", "x/y", "--overwrite"],
                &[
                    ("GET repos/x/y/labels", 200, LABELS),
                    ("GET repos/o/r/labels", 200, r#"[{"id":1,"name":"bug","color":"000000"}]"#),
                    ("PATCH repos/o/r/labels/1", 200, r#"{"id":1,"name":"bug"}"#),
                    ("POST repos/o/r/labels", 403, NO),
                ],
                &["label bug was updated"],
                "copy label to do",
                &["fjo label clone x/y -R o/r --update-existing"],
            ),
            (
                &[
                    "label",
                    "import",
                    "src/cmd/dry_run_tests/fixtures/labels.txt",
                    "--update-existing",
                ],
                &[
                    ("GET repos/o/r/labels", 200, r#"[{"id":1,"name":"bug","color":"000000"}]"#),
                    ("PATCH repos/o/r/labels/1", 200, r#"{"id":1,"name":"bug"}"#),
                    ("POST repos/o/r/labels", 403, NO),
                ],
                &["label bug was updated"],
                "import label feature",
                &["fjo label import src/cmd/dry_run_tests/fixtures/labels.txt -R o/r \
                   --update-existing"],
            ),
            (
                &["repo", "create", "r", "--private", "--source", "/nonexistent/src", "--push"],
                &[("GET user", 200, r#"{"login":"o"}"#), ("POST user/repos", 201, REPO)],
                &["o/r was created (https://forge.test/o/r)", "remote origin is there"],
                "push to origin",
                &["git -C /nonexistent/src push -u origin HEAD"],
            ),
            (
                &["repo", "create", "r", "--private", "--clone"],
                &[("GET user", 200, r#"{"login":"o"}"#), ("POST user/repos", 201, REPO)],
                &["o/r was created (https://forge.test/o/r)"],
                "clone it",
                &["fjo repo clone o/r"],
            ),
            (
                &["repo", "create", "r", "--private", "--clone", "--cwd", "/"],
                &[("GET user", 200, r#"{"login":"o"}"#), ("POST user/repos", 201, REPO)],
                &["o/r was created (https://forge.test/o/r)"],
                "clone it",
                &["fjo repo clone o/r --cwd /"],
            ),
            (
                &["repo", "fork", "o/r", "--clone"],
                &[("GET repos/o/r", 200, REPO), ("POST repos/o/r/forks", 202, FORK)],
                &["fork me/r was created (https://forge.test/me/r)"],
                "clone it",
                &["git clone https://forge.test/me/r.git r && \
                     git -C r remote add upstream https://forge.test/o/r.git && \
                     git -C r config --local remote.upstream.fjo-resolved base"],
            ),
            (
                &["project", "card", "add", "5", "--project", "Board", "--column", "To do"],
                &[
                    ("GET ~/projects", 200, BOARDS),
                    ("GET ~/projects/1", 200, BOARD),
                    ("GET ~/issues/5", 200, r#"<div data-issue-id="50"></div>"#),
                    ("POST ~/issues/projects", 200, "<p>ok</p>"),
                    ("POST ~/projects/1/3/move", 403, "<p>no</p>"),
                ],
                &["#5 was put on \"Board\""],
                "move it to column \"To do\"",
                &["fjo project card move 5 -R o/r --project Board --to 'To do'"],
            ),
        ];
        let git = || {
            let checkout = testing::checkout().with_rev("HEAD");
            checkout.with_response(GitOutput::failure(128, "fatal: the disk is full"))
        };
        for (argv, routes, done, step, retry) in cases {
            let mut argv = argv.to_vec();
            if !matches!(argv[0], "repo" | "admin") {
                argv.extend(["-R", "o/r"]);
            }
            if done.is_empty() {
                // Nothing went through before the refusal, so it is the command's own error.
                let e = testing::run_argv(&argv, serving(routes), git).unwrap_err();
                assert!(matches!(e.kind(), ErrorKind::Forbidden { .. }), "{argv:?}: {e:?}");
                continue;
            }
            let (code, was_done, failed, mut with) = stopped(&argv, routes, git);
            for retry in &mut with {
                // A body that fits on no command line is in a file, and there whole.
                if let Some((_, rest)) = retry.split_once("--body-file ") {
                    let file = rest.split(' ').next().unwrap_or_default().to_owned();
                    assert_eq!(std::fs::read_to_string(&file).expect(&file), "one\ntwo");
                    std::fs::remove_file(&file).expect(&file);
                    *retry = retry.replace(&file, "FILE");
                }
            }
            assert_eq!(was_done, *done, "{argv:?}");
            assert_eq!(failed, *step, "{argv:?}");
            assert_eq!(with, *retry, "{argv:?}");
            assert!(!matches!(code, 0 | 2), "{argv:?}: {code}");
        }
    }

    /// Bug this prevents: a checkout half rewired, with nothing to say which half. The failed
    /// step's command comes first, then those of the steps after it, which run only once it has
    /// worked: they build on it.
    #[test]
    fn a_failed_step_leaves_the_commands_of_the_steps_after_it() {
        let step = |name: &str, ok: bool| Local {
            doing: format!("take {name}"),
            done: format!("{name} was taken"),
            by: super::git(None, &["take", name]),
            act: Box::new(move || match ok {
                true => Ok(()),
                false => Err(forgejo_core::error::usage("no")),
            }),
        };
        let plan = || vec![step("one", true), step("two", false), step("a third", true)];
        let e = Steps::default().take(plan()).unwrap_err();
        assert_eq!(e.exit_code(), 1, "not a usage error's 2: {e:?}");
        let ErrorKind::PartlyDone { what, failed, retry, .. } = e.kind() else { panic!("{e:?}") };
        assert_eq!((what.as_str(), failed[0].0.as_str()), ("one was taken", "take two"));
        let retry: Vec<String> = retry.iter().map(ToString::to_string).collect();
        assert_eq!(retry, ["git take two && git take 'a third'"]);
    }

    /// Several threads, or several jobs, are several requests: the ones before the refusal are
    /// said, and not asked for again.
    #[test]
    fn a_list_of_writes_that_stops_says_how_far_it_came() {
        let on = |fake, method: &str, path: &str, status, body: &str| {
            testing::on(fake, method, path, Canned::json(status, body))
        };
        let sent = std::sync::atomic::AtomicUsize::new(0);
        let fake = on(testing::transport(), "GET", "/api/v1/repos/o/r/pulls/5", 200, PR);
        let reviews = testing::one_page(r#"[{"id":9,"state":"COMMENT","comments_count":2}]"#);
        let fake = testing::on(fake, "GET", "/api/v1/repos/o/r/pulls/5/reviews", reviews);
        let fake = on(fake, "GET", "/api/v1/repos/o/r/pulls/5/reviews/9/comments", 200, THREADS);
        let fake = testing::on_fn(fake, "POST", "/o/r/issues/resolve_conversation", move |_| {
            match sent.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => testing::empty(),
                _ => Canned::html(400, "<p>no</p>"),
            }
        });
        let argv = ["pr", "resolve", "5", "--comment", "123", "--comment", "130", "-R", "o/r"];
        let e = testing::run_argv(&argv, Arc::new(fake), testing::checkout).unwrap_err();
        let ErrorKind::PartlyDone { what, retry, .. } = e.kind() else { panic!("{e:?}") };
        assert_eq!(what, "the thread of comment 123 is resolved");
        let retry = retry[0].to_string();
        assert!(retry.ends_with(" -R o/r --comment 130"), "{retry}");

        let run = r#"{"id":7,"index_in_repo":3,"status":"failure"}"#;
        let fake = on(testing::transport(), "GET", "/api/v1/repos/o/r/actions/runs/7", 200, run);
        let fake = on(fake, "GET", "/api/v1/repos/o/r/actions/runs/7/jobs", 200, JOBS);
        let fake = [(11, 204, ""), (12, 400, NO)].iter().fold(fake, |fake, (id, status, body)| {
            let job = format!("/api/v1/repos/o/r/actions/jobs/{id}");
            let now = format!(r#"{{"id":{id},"status":"failure","attempt":1}}"#);
            let fake = on(fake, "GET", &job, 200, &now);
            on(fake, "POST", &format!("{job}/rerun"), *status, body)
        });
        let argv = ["run", "rerun", "7", "--failed", "-R", "o/r"];
        let e = testing::run_argv(&argv, Arc::new(fake), testing::checkout).unwrap_err();
        let ErrorKind::PartlyDone { what, retry, .. } = e.kind() else { panic!("{e:?}") };
        assert_eq!(what, "job a of run 7 was rerun");
        let retry = retry[0].to_string();
        assert!(retry.starts_with("fjo run rerun 7") && retry.ends_with("--failed"), "{retry}");
    }

    /// What can be checked before the first write is, so that a mistake there changes nothing:
    /// a directory that is no repository, a remote name that is taken, an asset already there,
    /// two files that would be one asset.
    #[test]
    fn a_mistake_found_on_this_side_stops_a_command_before_its_first_write() {
        let nowhere: Checkout = FakeGit::not_a_repo;
        let taken = || testing::checkout().with_remote("upstream", "https://forge.test/z/z.git");
        let elsewhere = || FakeGit::repo().with_remote("upstream", "https://forge.test/z/z.git");
        let other = || FakeGit::repo().with_remote("origin", "https://forge.test/z/z.git");
        let pushes_elsewhere = || {
            let (fetch, push) = ("https://forge.test/o/r.git", "https://forge.test/z/z.git");
            FakeGit::repo().with_split_remote("origin", fetch, push)
        };
        let cases: &[(&[&str], Checkout)] = &[
            (&["repo", "create", "r", "--private", "--source", "."], nowhere),
            // `origin` is another repository, which a push would go to.
            (&["repo", "create", "r", "--private", "--source", ".", "--push"], other),
            (&["repo", "create", "r", "--private", "--source", "."], other),
            (&["repo", "create", "r", "--private", "--source", ".", "--push"], pushes_elsewhere),
            (&["repo", "fork", "o/r", "--remote"], nowhere),
            (&["repo", "fork", "o/r", "--remote"], taken),
            // The clone would go to `src`, which is there and holds something.
            (&["repo", "create", "src", "--private", "--clone"], nowhere),
            (&["repo", "fork", "o/r", "--clone", "--fork-name", "src"], nowhere),
            // No remote is o/r, and the name it would be added under is another repository's.
            (&["repo", "fork", "o/r", "--remote"], elsewhere),
            (
                &["release", "upload", "v1", "src/lib.rs", "Cargo.toml", "-R", "o/r"],
                testing::checkout,
            ),
            (
                &[
                    "release",
                    "upload",
                    "v1",
                    "src/lib.rs",
                    "../forgejo-core/src/lib.rs",
                    "-R",
                    "o/r",
                ],
                testing::checkout,
            ),
            (
                &[
                    "release",
                    "upload",
                    "v1",
                    "Cargo.toml",
                    "../forgejo-core/Cargo.toml",
                    "--clobber",
                    "-R",
                    "o/r",
                ],
                testing::checkout,
            ),
            (
                &[
                    "release",
                    "create",
                    "v2",
                    "src/lib.rs",
                    "../forgejo-core/src/lib.rs",
                    "-R",
                    "o/r",
                ],
                testing::checkout,
            ),
        ];
        for (argv, git) in cases {
            let fake = serving(&[
                ("GET repos/o/r/releases/tags/v1", 200, RELEASE),
                ("GET ~/projects", 200, BOARDS),
                ("GET ~/projects/1", 200, BOARD),
                ("GET ~/issues/5", 200, r#"<div data-issue-id="50"></div>"#),
                ("GET user", 200, r#"{"login":"o"}"#),
                ("GET repos/o/r", 200, REPO),
            ]);
            testing::run_argv(argv, fake.clone(), *git).unwrap_err();
            let sent = testing::requests(&fake);
            assert!(sent.iter().all(|r| r.starts_with("GET ")), "{argv:?}: {sent:?}");
        }
    }

    /// Bug this prevents: `pr close -d` failing because the branch was deleted before it, by the
    /// person who pushed it or by an earlier close. What was asked for is so. The same for the
    /// tag of a release, which a draft may never have had.
    #[test]
    fn a_branch_or_a_tag_that_is_already_gone_is_not_a_failure() {
        let cases: &[(&[&str], Routes)] = &[
            (
                &["pr", "close", "5", "-d", "-R", "o/r"],
                &[
                    ("GET repos/o/r/pulls/5", 200, PR),
                    ("GET repos/o/r/pulls", 200, "[]"),
                    ("PATCH repos/o/r/pulls/5", 201, PR),
                    ("GET repos/o/r/branches/fix%2Fa", 200, r#"{"name":"fix/a"}"#),
                    ("DELETE repos/o/r/branches/fix%2Fa", 404, NO),
                ],
            ),
            // What Forgejo answers for a branch that is not there.
            (
                &["pr", "close", "5", "-d", "-R", "o/r"],
                &[
                    ("GET repos/o/r/pulls/5", 200, PR),
                    ("GET repos/o/r/pulls", 200, "[]"),
                    ("PATCH repos/o/r/pulls/5", 201, PR),
                    ("DELETE repos/o/r/branches/fix%2Fa", 500, NO),
                    ("GET repos/o/r/branches/fix%2Fa", 404, NO),
                ],
            ),
            (
                &["release", "delete", "v1", "--cleanup-tag", "--yes", "-R", "o/r"],
                &[
                    ("GET repos/o/r/releases/tags/v1", 200, RELEASE),
                    ("DELETE repos/o/r/releases/7", 204, ""),
                    ("GET repos/o/r/git/refs/tags", 200, "[]"),
                    ("GET repos/o/r/releases", 200, "[]"),
                    ("GET repos/o/r", 200, REPO),
                    ("DELETE repos/o/r/tags/v1", 404, NO),
                ],
            ),
        ];
        for (argv, routes) in cases {
            crate::runtime::testing::probe_404();
            let fake = serving(routes);
            let (result, said) = testing::run_captured(argv, fake.clone(), testing::checkout);
            result.unwrap_or_else(|e| panic!("{argv:?}: {e:?}"));
            assert!(!said.contains("git tag"), "{argv:?}: {said}");
            let sent = testing::requests(&fake);
            let branch = sent.iter().filter(|r| r.contains("DELETE") && r.contains("branches"));
            assert!(branch.count() <= 1, "{argv:?}: {sent:?}");
        }
    }

    /// `label clone --overwrite` run again after it stopped: a label it has already copied is
    /// the same as its source by then, and gets no request.
    #[test]
    fn a_label_that_is_already_the_same_is_not_written_again() {
        let fake = serving(&[
            ("GET repos/x/y/labels", 200, LABELS),
            ("GET repos/o/r/labels", 200, LABELS),
        ]);
        let argv = ["label", "clone", "x/y", "--overwrite", "-R", "o/r"];
        let (result, said) = testing::run_captured(&argv, fake.clone(), testing::checkout);
        result.unwrap();
        assert!(said.starts_with("Copied 3 labels"), "{said}");
        let sent = testing::requests(&fake);
        assert!(sent.iter().all(|r| r.starts_with("GET ")), "{sent:?}");
    }

    /// A dry run stops at the first write as before: nothing was done, so nothing says it was.
    #[test]
    fn a_dry_run_of_two_writes_is_still_a_dry_run() {
        let argv = ["issue", "close", "5", "-c", "done", "-R", "o/r", "--dry-run"];
        let there = serving(&[("GET repos/o/r/issues/5", 200, ISSUE)]);
        let e = testing::run_argv(&argv, there, testing::checkout).unwrap_err();
        assert!(forgejo_core::dry_run::withheld(&e), "{e:?}");
    }
}
