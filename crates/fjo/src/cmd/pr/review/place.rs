//! Which lines an inline comment can be on: those that the diff of its commit shows.
//!
//! Forgejo answers 200 to a comment on a path or a line that does not exist, and files it where no
//! view will ever show it; and a 500 to one on a line the old version does not have, having filed
//! the comments before it. So each is held against the diff before anything is sent.
//!
//! The diff is that of the commit the review is of, from the merge base to it, as the pull
//! request's page has it. For the head as the pull request's own ref has it, Forgejo serves it
//! ([`super::last_look`]). For another commit no route of its API
//! does, so it is made here, from the two versions of each file that has a comment.

use forgejo_client::Api;
use forgejo_core::Result;
use forgejo_model::CreatePullReviewComment;
use futures::StreamExt;

use super::super::common::{self, Found};
use super::create::{LineComment, Side};
use super::diff_review;
use super::last_look::Heads;
use crate::cmd::diff_view::{self, Change};
use crate::cmd::support::usage;

/// The diff of one commit of a pull request, as far as comments are held against it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    /// The commit: `None` when the server does not say what the head is.
    pub commit: Option<String>,
    files: Vec<Section>,
}

/// What it shows of one file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Section {
    /// The path before the change.
    old: String,
    /// The path after it; the old one for a file it deletes.
    new: String,
    change: Change,
    /// The hunks.
    text: String,
}

impl Shown {
    /// What `diff`, the one of `commit`, shows.
    pub fn of_diff(commit: Option<String>, diff: &str) -> Self {
        let files = diff_view::files(diff.as_bytes()).into_iter().map(|f| Section {
            old: f.old_path,
            new: f.new_path,
            change: f.change,
            text: String::from_utf8_lossy(f.text).into_owned(),
        });
        Self { commit, files: files.collect() }
    }

    /// What the diff of `commit` shows of the files `comments` are on; of the head, all of it.
    pub async fn of_commit(
        api: &Api,
        found: &Found,
        commit: &str,
        comments: &[LineComment],
    ) -> Result<Self> {
        if comments.is_empty() {
            return Ok(Self { commit: Some(commit.to_owned()), files: Vec::new() });
        }
        // The diff Forgejo serves is of the pull request's own ref, whatever the branch is at.
        if common::head_sha(&found.pr).as_deref() == Some(commit) {
            let diffed = head_diff(api, found).await?;
            if diffed.heads.own.as_deref() == Some(commit) {
                return Ok(diffed.shown());
            }
        }
        let paths: std::collections::BTreeSet<&str> =
            comments.iter().map(|c| c.path.as_str()).collect();
        let mut files = Vec::new();
        for path in paths {
            let before = file_at(api, found, path, &found.pr.merge_base).await?;
            let after = file_at(api, found, path, commit).await?;
            files.extend(Section::between(path, before, after));
        }
        Ok(Self { commit: Some(commit.to_owned()), files })
    }

    /// `comments` in the API's shape, once each is known to be on a line shown.
    pub fn place(
        &self,
        found: &Found,
        comments: &[LineComment],
    ) -> Result<Vec<CreatePullReviewComment>> {
        comments.iter().map(|c| self.place_one(found, c)).collect()
    }

    /// One comment of [`Shown::place`].
    ///
    /// A renamed file has two names, and Forgejo looks a line up in the version it is of: a comment
    /// on a removed line has to carry the old name (the new one is a 500, "no such path"), one on
    /// an added line the new.
    fn place_one(
        &self,
        found: &Found,
        LineComment { path, line, body, side }: &LineComment,
    ) -> Result<CreatePullReviewComment> {
        let (n, side) = (found.pr.number, *side);
        // A name can be of two files, one renamed or deleted and one added in its place: the one
        // that has the side is meant.
        let named = |name: fn(&Section) -> &String, without: Change| {
            let has = || self.files.iter().filter(|f| name(f) == path);
            has().find(|f| f.change != without).or_else(|| has().next())
        };
        let new = named(|f| &f.new, Change::Deleted);
        let old = named(|f| &f.old, Change::Added);
        let file = match side {
            Side::New => new.or(old),
            Side::Old => old.or(new),
        };
        let Some(file) = file else {
            let list = found.command("pr files").operand(&n.to_string());
            return Err(usage(format!(
                "{path} is not among the files #{n} changes, and Forgejo would file a comment on \
                 it where nobody can see it; `{list}` lists the ones it does"
            )));
        };
        match side {
            Side::New if file.change == Change::Deleted => {
                return Err(usage(format!(
                    "#{n} deletes {path}, so its lines are all old ones: use --old-line \
                     (old_position)"
                )));
            }
            Side::New if file.new != *path => {
                return Err(usage(format!(
                    "#{n} renames {path} to {0}; comment on a line of the new version as {0}",
                    file.new
                )));
            }
            Side::Old if file.change == Change::Added => {
                return Err(usage(format!(
                    "#{n} adds {path}, so it has no old lines: use --line (new_position)"
                )));
            }
            Side::New | Side::Old => {}
        }
        let shown = diff_review::shown(&file.text, side);
        if !shown.iter().any(|lines| lines.contains(line)) {
            let ranges: Vec<String> =
                shown.iter().map(|r| format!("{}-{}", r.start(), r.end())).collect();
            let which = if side == Side::New { "new" } else { "old" };
            let at = self.commit.as_deref();
            let at = at.map_or_else(String::new, |c| format!(" at {}", super::short(c)));
            return Err(usage(format!(
                "line {line} of {path} is not in the diff of #{n}{at}, where the comment would \
                 be looked for; {}",
                if ranges.is_empty() {
                    format!("the diff shows no line of its {which} version")
                } else {
                    format!("of the {which} version it shows lines {}", ranges.join(", "))
                }
            )));
        }
        // The other side is left out rather than sent as 0, which is what the API reads an absent
        // position as.
        let path = if side == Side::New { &file.new } else { &file.old };
        Ok(CreatePullReviewComment {
            path: Some(path.clone()),
            body: Some(body.clone()),
            new_position: (side == Side::New).then_some(*line),
            old_position: (side == Side::Old).then_some(*line),
            extra_lines_count: None,
        })
    }
}

impl Section {
    /// The change of `path` from `before` to `after`, `None` where it is not there; no section when
    /// there is no change. A renamed file is one deleted and one added here: more of its lines are
    /// taken for shown, and none that Forgejo could not find.
    fn between(path: &str, before: Option<Vec<u8>>, after: Option<Vec<u8>>) -> Option<Self> {
        let change = match (&before, &after) {
            (None, None) => return None,
            (Some(before), Some(after)) if before == after => return None,
            (None, Some(_)) => Change::Added,
            (Some(_), None) => Change::Deleted,
            (Some(_), Some(_)) => Change::Modified,
        };
        let (before, after) = (before.unwrap_or_default(), after.unwrap_or_default());
        let text = if before.contains(&0) || after.contains(&0) {
            String::new()
        } else {
            let (before, after) =
                (String::from_utf8_lossy(&before), String::from_utf8_lossy(&after));
            let diff = similar::TextDiff::from_lines(before.as_ref(), after.as_ref());
            // What `git diff` shows around a change.
            diff.unified_diff().context_radius(3).to_string()
        };
        Some(Self { old: path.to_owned(), new: path.to_owned(), change, text })
    }
}

/// `path` as `commit` has it; `None` when it does not.
async fn file_at(api: &Api, found: &Found, path: &str, commit: &str) -> Result<Option<Vec<u8>>> {
    let query = forgejo_client::query::RepoGetRawFileQuery::default().with_ref(commit);
    let (owner, name) = (&found.slug.owner, &found.slug.name);
    let mut body = match api.repo().get_raw_file(owner, name, path, &query).await {
        Ok((_, body)) => body,
        Err(e) if e.answered_not_found() => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut all = Vec::new();
    while let Some(chunk) = body.next().await {
        all.extend_from_slice(&chunk?);
    }
    Ok(Some(all))
}

/// The diff of a pull request that Forgejo serves, and the heads it had then: the diff is of
/// `heads.own`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diffed {
    pub heads: Heads,
    pub diff: String,
}

impl Diffed {
    pub fn shown(&self) -> Shown {
        Shown::of_diff(self.heads.own.clone(), &self.diff)
    }
}

/// The diff of the pull request, once Forgejo has caught up with the last push.
///
/// A head that moved while the diff was read is refused, as the two could be of different commits.
pub async fn head_diff(api: &Api, found: &Found) -> Result<Diffed> {
    let query = forgejo_client::query::RepoDownloadPullDiffOrPatchQuery::default();
    let (slug, n) = (&found.slug, found.pr.number);
    let (owner, name) = (&slug.owner, &slug.name);
    let heads = Heads::settled(api, slug, &found.pr).await?;
    let diff =
        api.repo().download_pull_diff_or_patch(owner, name, found.index(), "diff", &query).await?;
    let now = api.repo().get_pull_request(owner, name, found.index()).await?;
    if common::head_sha(&now) != common::head_sha(&found.pr)
        || Heads::of(api, slug, &now).await? != heads
    {
        return Err(super::conflict(
            format!("pull request #{n}"),
            "changed",
            format!("a push moved the head of #{n} while its diff was read; run the review again"),
        ));
    }
    Ok(Diffed { heads, diff })
}

#[cfg(test)]
mod tests {
    use forgejo_core::http::transport::Canned;

    use super::super::testing::{DIFF, HEAD};
    use super::*;
    use crate::cmd::support::testing;

    const OLDER: &str = "fff1111000000000000000000000000000000000";
    const BASE: &str = "def0000000000000000000000000000000000000";

    fn found() -> Found {
        let pr = serde_json::json!({"number": 42, "head": {"sha": HEAD}, "merge_base": BASE});
        let slug = forgejo_core::types::RepoSlug::new("o", "r");
        Found { slug, pr: serde_json::from_value(pr).unwrap() }
    }

    /// `spec` as `flag` reads it: PATH:LINE=TEXT.
    fn comment(flag: &str, spec: &str) -> LineComment {
        let (at, body) = spec.split_once('=').unwrap();
        let (path, line) = at.rsplit_once(':').unwrap();
        let side = if flag == "--line" { Side::New } else { Side::Old };
        let (path, body) = (path.to_owned(), body.to_owned());
        LineComment { path, line: line.parse().unwrap(), body, side }
    }

    /// Where each comment is sent, or why it is not.
    fn placed(flag: &str, spec: &str) -> std::result::Result<serde_json::Value, String> {
        let shown = Shown::of_diff(Some(HEAD.to_owned()), DIFF);
        let sent = shown.place(&found(), &[comment(flag, spec)]);
        sent.map(|c| serde_json::to_value(&c[0]).unwrap()).map_err(|e| {
            assert_eq!(e.exit_code(), 2);
            e.to_string()
        })
    }

    /// Bug this prevents: a comment where nobody sees it. Forgejo files one on a path or a line that
    /// is not in the diff, and answers a 500 to a removed line of a renamed file under its new name.
    #[test]
    fn a_comment_is_on_a_line_of_the_diff_under_the_name_of_that_version() {
        let new = |path: &str, line: i64| {
            Ok(serde_json::json!({"path": path, "body": "x", "new_position": line}))
        };
        let old = |path: &str, line: i64| {
            Ok(serde_json::json!({"path": path, "body": "x", "old_position": line}))
        };
        assert_eq!(placed("--line", "README.md:2=x"), new("README.md", 2));
        assert_eq!(placed("--old-line", "README.md:2=x"), old("README.md", 2));
        assert_eq!(placed("--line", "src/new.rs:10=x"), new("src/new.rs", 10));
        assert_eq!(placed("--old-line", "src/new.rs:9=x"), old("src/old.rs", 9));
        assert_eq!(placed("--old-line", "src/old.rs:9=x"), old("src/old.rs", 9));
        assert_eq!(placed("--old-line", "gone.rs:1=x"), old("gone.rs", 1));
        for (flag, spec, why) in [
            ("--line", "src/nwe.rs:3=x", "not among the files #42 changes"),
            ("--line", "src/old.rs:9=x", "renames src/old.rs to src/new.rs"),
            ("--line", "gone.rs:1=x", "use --old-line"),
            ("--old-line", "added.rs:1=x", "use --line"),
            ("--line", "README.md:99=x", "it shows lines 1-3"),
            ("--old-line", "src/old.rs:11=x", "it shows lines 9-10"),
        ] {
            let said = placed(flag, spec).unwrap_err();
            assert!(said.contains(why), "{flag} {spec}: {said}");
        }
    }

    /// Bug this prevents: "#42 adds a.txt, so it has no old lines" of a file that was moved away and
    /// replaced, as the new one is first in the diff.
    #[test]
    fn of_two_files_of_one_name_the_one_with_that_side_is_meant() {
        let added = "diff --git a/a b/a\nnew file mode 100644\n--- /dev/null\n+++ b/a\n\
                     @@ -0,0 +1 @@\n+new\n";
        let moved = "diff --git a/a b/b\nrename from a\nrename to b\n--- a/a\n+++ b/b\n\
                     @@ -7 +7 @@\n-was\n+is\n";
        let gone = "diff --git a/a b/a\ndeleted file mode 120000\n--- a/a\n+++ /dev/null\n\
                    @@ -7 +0,0 @@\n-was\n";
        for diff in [[added, moved], [moved, added], [added, gone], [gone, added]] {
            let shown = Shown::of_diff(None, &diff.concat());
            let on = |flag, spec| shown.place(&found(), &[comment(flag, spec)]).unwrap()[0].clone();
            assert_eq!(on("--line", "a:1=x").new_position, Some(1));
            let old = on("--old-line", "a:7=x");
            assert_eq!((old.path.as_deref(), old.old_position), (Some("a"), Some(7)));
        }
    }

    /// Bug this prevents: the comments of a review of an older commit filed where nobody sees them,
    /// as the lines of the head were the only ones known.
    #[tokio::test]
    async fn the_lines_of_an_older_commit_are_those_its_own_diff_shows() {
        let lines =
            |n: std::ops::RangeInclusive<u32>| n.map(|n| format!("{n}\n")).collect::<String>();
        let f = testing::on_fn(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/raw/a.txt",
            move |call| match call.query.as_str() {
                q if q.contains(BASE) => Canned::text(200, lines(1..=20)),
                q if q.contains(OLDER) => {
                    Canned::text(200, lines(1..=20).replace("10\n", "ten\nand more\n"))
                }
                q => panic!("{q}"),
            },
        );
        let missing = || Canned::json(404, r#"{"message":"no"}"#);
        let f = testing::on(f, "GET", "/api/v1/repos/o/r/raw/other", missing());
        let f = testing::on_fn(f, "GET", "/api/v1/repos/o/r/raw/new", move |call| {
            let at_base = call.query.contains(BASE);
            if at_base { missing() } else { Canned::text(200, "x\n") }
        });
        let api = testing::api(std::sync::Arc::new(f));
        let place = async |flag: &str, spec: &str| {
            let comments = [comment(flag, spec)];
            let shown = Shown::of_commit(&api, &found(), OLDER, &comments).await.unwrap();
            shown.place(&found(), &comments).map(|_| ()).map_err(|e| e.to_string())
        };
        for (flag, spec) in [
            ("--line", "a.txt:7=x"),
            ("--line", "a.txt:14=x"),
            ("--old-line", "a.txt:13=x"),
            ("--line", "new:1=x"),
        ] {
            assert_eq!(place(flag, spec).await, Ok(()), "{flag} {spec}");
        }
        for (flag, spec, why) in [
            ("--line", "a.txt:6=x", "at fff1111000, where the comment would be looked for"),
            ("--line", "a.txt:15=x", "it shows lines 7-14"),
            ("--old-line", "a.txt:14=x", "it shows lines 7-13"),
            ("--old-line", "new:1=x", "use --line"),
            ("--line", "other:1=x", "not among the files"),
        ] {
            let said = place(flag, spec).await.unwrap_err();
            assert!(said.contains(why), "{flag} {spec}: {said}");
        }
    }
}
