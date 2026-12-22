//! `fjo issue comment` and `fjo pr comment`: add a comment, or edit or delete one, named by its id
//! or as your last one.
//!
//! A pull request is an issue to Forgejo's comment routes, so the two commands differ in how they
//! find its number and in the words they print, and in nothing else.
//!
//! # A comment id is not an issue number
//!
//! `/issues/comments/{id}` takes a number that one repository's issues share, and a wrong one is a
//! real comment on another issue. A comment named by id is read first, and refused unless it is on
//! the issue or pull request the command names.

use clap::Args as ClapArgs;
use forgejo_client::query::IssueGetCommentsQuery;
use forgejo_core::dry_run::withheld;
use forgejo_core::error::render::Command;
use forgejo_core::error::{Error, ErrorKind, Resource, Result};
use forgejo_core::types::ids::{CommentId, IssueIndex};
use forgejo_model::{Comment, CreateIssueCommentOption, EditIssueCommentOption};

use super::attachment::{AttachArg, Files, Host};
use super::meta::{At, Rest};
use crate::args::YesArg;
use crate::cmd::support::editor::{self, BodySource};
use crate::cmd::support::interact::{self, Action, Holds, Interact, Needed};
use crate::cmd::support::steps::Steps;
use crate::cmd::support::{self, Emit, Ext};

/// What `issue comment` and `pr comment` take beside the issue or pull request. None of the four
/// that name a comment adds one.
#[derive(Debug, Default, ClapArgs)]
pub struct CommentOpts {
    /// Comment body
    #[arg(short = 'b', long, value_name = "TEXT")]
    pub body: Option<String>,

    /// Read the comment from a file; '-' reads stdin
    #[arg(short = 'F', long = "body-file", value_name = "FILE")]
    pub body_file: Option<String>,

    // Seeded with the text of -b or -F, or with the comment that is edited.
    #[arg(short = 'e', long, help = support::WHOLE_BUFFER_HELP)]
    pub editor: bool,

    /// Edit this comment instead of adding one. This is a comment id, not an issue number, as
    /// `view --comments` prints it
    #[arg(long, value_name = "COMMENT-ID", value_parser = crate::args::refusing::<CommentId>)]
    pub edit: Option<CommentId>,

    /// Edit your last comment on it
    #[arg(long, conflicts_with = "edit")]
    pub edit_last: bool,

    /// Delete this comment: a comment id, as --edit takes
    #[arg(
        long,
        value_name = "COMMENT-ID",
        value_parser = crate::args::refusing::<CommentId>,
        conflicts_with_all = ["edit", "edit_last", "body", "body_file", "editor", "attachment"]
    )]
    pub delete: Option<CommentId>,

    /// Delete your last comment on it
    #[arg(
        long,
        conflicts_with_all =
            ["edit", "edit_last", "delete", "body", "body_file", "editor", "attachment"]
    )]
    pub delete_last: bool,

    #[command(flatten)]
    pub attach: AttachArg,

    #[command(flatten)]
    pub yes: YesArg,
}

/// The comment a command is about.
#[derive(Debug, Clone, Copy)]
enum Which {
    Id(CommentId),
    Last,
}

/// The one thing a command does.
#[derive(Debug, Clone, Copy)]
enum Act {
    Add,
    Edit(Which),
    Delete(Which),
}

impl CommentOpts {
    fn act(&self) -> Act {
        match (self.edit, self.delete) {
            (Some(id), _) => Act::Edit(Which::Id(id)),
            (None, Some(id)) => Act::Delete(Which::Id(id)),
            (None, None) if self.edit_last => Act::Edit(Which::Last),
            (None, None) if self.delete_last => Act::Delete(Which::Last),
            (None, None) => Act::Add,
        }
    }

    /// Whether a text was asked for, in any of the three ways.
    fn texts(&self) -> bool {
        self.body.is_some() || self.body_file.is_some() || self.editor
    }

    /// Each flag a browser takes no part of, and whether it was given.
    pub fn given(&self) -> [(&'static str, bool); 8] {
        [
            ("--body", self.body.is_some()),
            ("--body-file", self.body_file.is_some()),
            ("--editor", self.editor),
            ("--edit", self.edit.is_some()),
            ("--edit-last", self.edit_last),
            ("--delete", self.delete.is_some()),
            ("--delete-last", self.delete_last),
            ("--attachment", !self.attach.files.is_empty()),
        ]
    }

    /// The text of the comment, which `before` is the text of when it is there already.
    ///
    /// Asked for where nothing gave one: an edit in the editor, as an amend of what is there, and
    /// a new comment on one line.
    fn text(&self, interact: &Interact, before: Option<&str>) -> Result<String> {
        let source = BodySource {
            text: self.body.as_deref(),
            file: self.body_file.as_deref(),
            names: editor::BODY,
        };
        let given = source.read(&mut std::io::stdin())?;
        let blank = |text: &str| text.trim().is_empty();
        if self.editor || (before.is_some() && given.is_none() && interact::may_prompt()) {
            let seed = given.as_deref().or(before).unwrap_or_default();
            let text = interact.edit(seed, Ext::Markdown, Holds::Body)?;
            return if blank(&text) { Err(interact::cancelled()) } else { Ok(text) };
        }
        match given {
            Some(text) if !blank(&text) => Ok(text),
            _ if before.is_none() && interact::may_prompt() => {
                let text = interact::ask(Needed::Flag("--body"), "Comment", None)?;
                if blank(&text) { Err(interact::cancelled()) } else { Ok(text) }
            }
            Some(_) => {
                let instead = before.map_or("", |_| "; --delete removes a comment");
                Err(support::usage(format!("the text given for the comment is empty{instead}")))
            }
            None => Err(support::missing(
                "-b/--body, -F/--body-file or -e/--editor",
                "the text of a comment",
            )),
        }
    }
}

/// The issue or pull request whose comments, or files, a command is about.
#[derive(Clone, Copy)]
pub struct On<'a> {
    pub at: At<'a>,
    pub index: IssueIndex,
    /// The group of the commands printed for it: `issue` or `pr`.
    pub group: &'static str,
}

impl On<'_> {
    /// `fjo {group} {verb} {n}`.
    pub fn command(&self, verb: &str) -> Command {
        support::command(&format!("{} {verb}", self.group))
            .with_repo(self.at.slug)
            .operand(&self.index.to_string())
    }
}

pub async fn run(
    on: On<'_>,
    opts: &CommentOpts,
    interact: &Interact,
    emit: &mut Emit,
) -> Result<()> {
    let issues = on.at.api.issue();
    let files = Files::named(&opts.attach.files, None)?;
    files.refuse_unwanted(on.at.api).await?;
    let (owner, repo) = (&on.at.slug.owner, &on.at.slug.name);
    let mut steps = Steps::default();
    // What a dry run withheld. Of a new comment nothing more can be shown: its id is not known.
    let mut shown = None;
    let mut written = false;
    let mut comment = match opts.act() {
        Act::Delete(which) => {
            return delete(on, find(on, which).await?, opts.yes, emit).await;
        }
        Act::Add => {
            let body = opts.text(interact, None)?;
            let option = CreateIssueCommentOption { body, ..Default::default() };
            let new = issues.create_comment(owner, repo, on.index.get(), &option);
            let new = new.await?;
            steps.done(format!("comment {} was added to #{} ({})", new.id, on.index, new.html_url));
            written = true;
            new
        }
        Act::Edit(which) => {
            let old = find(on, which).await?;
            files.refuse_taken(Host { on, comment: Some(old.id) }, &old.assets)?;
            if files.is_empty() || opts.texts() {
                let body = opts.text(interact, Some(&old.body))?;
                let option = EditIssueCommentOption { body, ..Default::default() };
                let edit = issues.edit_comment(owner, repo, old.id.get(), &option);
                match edit.await {
                    Ok(mut new) => {
                        // Forgejo leaves the files out of its answer to an edit.
                        new.assets = old.assets;
                        steps.done(format!("comment {} on #{} was edited", new.id, on.index));
                        written = true;
                        new
                    }
                    Err(e) if withheld(&e) => {
                        shown = Some(e);
                        old
                    }
                    Err(e) => return Err(e),
                }
            } else {
                old
            }
        }
    };
    if written {
        interact::delivered();
    }

    let host = Host { on, comment: Some(comment.id) };
    let mut rest = Rest::after(steps, on.command("comment"));
    let attached = files.attach(host, None, &mut rest).await?;
    written |= !attached.is_empty();
    comment.assets.extend(attached);
    let ended = rest.finish().and(shown.map_or(Ok(()), Err));
    // A comment that was changed is printed whatever failed after it.
    if !written && ended.is_err() {
        return ended;
    }
    support::print_and_end(ended, || emit.one_text(&comment, |_| format!("{}\n", comment.html_url)))
}

async fn delete(on: On<'_>, comment: Comment, yes: YesArg, emit: &mut Emit) -> Result<()> {
    // What it says, since an id says nothing, and "your last" may be another than you think.
    let line = comment.body.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
    let line: String = line.chars().take(60).collect();
    let what = format!("delete comment {} on #{} ({line:?})", comment.id, on.index);
    interact::confirm(yes, Action::Fragment(&what))?;
    let (owner, repo) = (&on.at.slug.owner, &on.at.slug.name);
    on.at.api.issue().delete_comment(owner, repo, comment.id.get()).await?;
    emit.one_text(&comment, |_| format!("Deleted comment {} on #{}\n", comment.id, on.index))
}

async fn find(on: On<'_>, which: Which) -> Result<Comment> {
    match which {
        Which::Id(id) => by_id(on, id).await,
        Which::Last => last_own(on).await,
    }
}

/// Your newest comment on the issue. The route answers with all of them at once, oldest first.
async fn last_own(on: On<'_>) -> Result<Comment> {
    let api = on.at.api;
    let me = api.user().get_current().await?.id;
    let query = IssueGetCommentsQuery::default();
    let (owner, repo) = (&on.at.slug.owner, &on.at.slug.name);
    let all = api.issue().get_comments(owner, repo, on.index.get(), &query).await?;
    let mine = |c: &Comment| c.user.as_ref().is_some_and(|u| u.id == me);
    all.into_iter().rev().find(mine).ok_or_else(|| {
        Error::new(ErrorKind::ResourceNotFound {
            kind: Resource::Comment,
            id: format!("of yours on #{}", on.index),
            slug: Some(on.at.slug.clone()),
            org: None,
            server_message: None,
        })
    })
}

/// Comment `id`, which must be on the issue.
pub async fn by_id(on: On<'_>, id: CommentId) -> Result<Comment> {
    let lists = || format!("`{}` lists them", on.command("view").flag("--comments"));
    let (owner, repo) = (&on.at.slug.owner, &on.at.slug.name);
    let comment = on.at.api.issue().get_comment(owner, repo, id.get()).await.map_err(|e| {
        // `GetIssueComment` answers 204 for what has an id among the comments and is none: a
        // review, a remark on a line of code, "closed this". It would for the deletion too.
        if matches!(e.kind(), ErrorKind::Decode { body_excerpt, .. } if body_excerpt.is_empty()) {
            return support::usage(format!(
                "{id} is a review, a part of one, or an event, and not a comment; {}",
                lists()
            ));
        }
        e.retarget_not_found(Resource::Comment, id, Some(on.at.slug)).with_hint(lists())
    })?;
    // One of the two is filled in, by the kind of what the comment is on.
    let url = [&comment.issue_url, &comment.pull_request_url].into_iter().find(|u| !u.is_empty());
    let there = url.and_then(|u| u.trim_end_matches('/').rsplit('/').next());
    if there != Some(on.index.to_string().as_str()) {
        return Err(support::usage(format!(
            "comment {id} is not on #{} but on {}; {}",
            on.index,
            there.map_or_else(|| "another issue".to_owned(), |n| format!("#{n}")),
            lists(),
        )));
    }
    Ok(comment)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;
    use serde_json::json;

    use clap::Parser as _;

    use super::*;
    use crate::cmd::support::testing as t;

    const AT: &str = "/api/v1/repos/o/r/issues";

    /// You are user 1. Issue 4 has your comments 10 and 12, and 11 and 13 of user 2, who took the
    /// login you had. Comment 99 is on issue 7, and 70 is a review.
    fn forge() -> FakeTransport {
        let comment = |id: i64, who: i64, on: i64| {
            let page = format!("https://forge.test/o/r/issues/{on}");
            json!({
                "id": id, "body": format!("c{id}\nmore"), "user": {"id": who, "login": "me"},
                "issue_url": page, "html_url": format!("{page}#issuecomment-{id}"),
                "assets": [{"id": 3, "name": "a.txt", "size": 1}],
            })
        };
        let all =
            json!([comment(10, 1, 4), comment(11, 2, 4), comment(12, 1, 4), comment(13, 2, 4)]);
        let pull = json!({"number": 5, "title": "p", "state": "open"});
        let fake = t::transport();
        let mut fake = [
            ("GET", "/api/v1/user".to_owned(), 200, json!({"id": 1, "login": "me"})),
            ("GET", format!("{AT}/4/comments"), 200, all),
            ("GET", format!("{AT}/5/comments"), 200, json!([])),
            ("GET", "/api/v1/repos/o/r/pulls/5".to_owned(), 200, pull),
            ("POST", format!("{AT}/4/comments"), 201, comment(14, 1, 4)),
            ("POST", format!("{AT}/comments/14/assets"), 201, json!({"id": 8, "name": "b.txt"})),
            ("POST", format!("{AT}/comments/12/assets"), 201, json!({"id": 8, "name": "b.txt"})),
        ]
        .into_iter()
        .fold(fake, |fake, (method, path, status, answer)| {
            t::on(fake, method, &path, Canned::json(status, answer.to_string()))
        });
        for (id, on) in [(10, 4), (12, 4), (99, 7)] {
            let path = format!("{AT}/comments/{id}");
            let answer = || Canned::json(200, comment(id, 1, on).to_string());
            fake = t::on(fake, "GET", &path, answer());
            fake = t::on(fake, "PATCH", &path, answer());
            fake = t::on(fake, "DELETE", &path, t::empty());
        }
        t::on(fake, "GET", &format!("{AT}/comments/70"), t::empty())
    }

    /// `fjo <argv> -R o/r`: how it ended, what it printed, and its writes.
    fn run(argv: &[&str], fake: FakeTransport) -> (Result<()>, String, Vec<String>) {
        let fake = Arc::new(fake);
        let argv: Vec<&str> = argv.iter().copied().chain(["-R", "o/r"]).collect();
        let (ran, out) = t::run_captured(&argv, fake.clone(), t::checkout);
        let writes = fake.calls().into_iter().filter(|c| c.method != "GET");
        (ran, out, writes.map(|c| format!("{} {}", c.method, c.path.replace(AT, ""))).collect())
    }

    #[test]
    fn a_comment_is_edited_or_deleted_by_its_id_or_as_your_last() {
        for (args, sent, said) in [
            (&["--edit", "10", "-b", "x"][..], "PATCH /comments/10", "#issuecomment-10\n"),
            // Not 13, the last of all, whose author has your login and not your id.
            (&["--edit-last", "-b", "x"], "PATCH /comments/12", "#issuecomment-12\n"),
            (&["--delete", "10", "--yes"], "DELETE /comments/10", "Deleted comment 10 on #4\n"),
            (&["--delete-last", "--yes"], "DELETE /comments/12", "Deleted comment 12 on #4\n"),
        ] {
            let argv: Vec<&str> = ["issue", "comment", "4"].iter().chain(args).copied().collect();
            let (ran, out, writes) = run(&argv, forge());
            ran.unwrap_or_else(|e| panic!("{argv:?}: {e:?}"));
            assert_eq!(writes, [sent], "{argv:?}");
            assert!(out.ends_with(said), "{argv:?}: {out}");
        }
    }

    /// Bug this prevents: `--delete 99` on issue 4 deleting a comment on issue 7, since the route
    /// takes any id of the repository; and a review, for which Forgejo answers a deletion with a
    /// success and does nothing, said to be deleted.
    #[test]
    fn a_comment_that_is_not_on_the_issue_is_left_alone() {
        for (id, says) in [("99", "is not on #4 but on #7"), ("70", "is a review")] {
            for args in [&["--delete", id, "--yes"][..], &["--edit", id, "-b", "x"]] {
                let argv: Vec<&str> =
                    ["issue", "comment", "4"].iter().chain(args).copied().collect();
                let (ran, out, writes) = run(&argv, forge());
                let e = ran.expect_err("not on the issue");
                assert_eq!((e.exit_code(), out.as_str(), writes.len()), (2, "", 0), "{argv:?}");
                assert!(e.to_string().contains(says), "{argv:?}: {e}");
                t::assert_pasteable(&e.to_string());
            }
        }
    }

    /// A deletion that nobody can confirm is refused, and names what it would delete by more than
    /// a number.
    #[test]
    fn a_deletion_without_yes_says_what_it_would_delete() {
        let (ran, _, writes) = run(&["issue", "comment", "4", "--delete-last"], forge());
        let e = ran.expect_err("nobody confirmed");
        assert_eq!((e.exit_code(), writes.len()), (2, 0), "{e:?}");
        assert!(e.to_string().contains("delete comment 12 on #4 (\"c12\")"), "{e}");
    }

    #[test]
    fn having_no_comment_there_is_not_found() {
        for flag in ["--edit-last", "--delete-last"] {
            let text = if flag == "--edit-last" { ["-b", "x"] } else { ["--yes", "--no-input"] };
            let argv = ["pr", "comment", "5", flag, text[0], text[1]];
            let (ran, _, writes) = run(&argv, forge());
            let e = ran.expect_err("none of yours");
            assert!(e.to_string().contains("of yours on #5"), "{e}");
            assert_eq!(writes.len(), 0);
        }
    }

    #[test]
    fn one_thing_is_asked_for_at_a_time() {
        for args in [
            &["--delete", "10", "-b", "x"][..],
            &["--delete-last", "-e"],
            &["--delete", "10", "--delete-last"],
            &["--edit", "10", "--edit-last"],
            &["--edit", "10", "--delete", "10"],
            &["--delete", "10", "--attachment", "Cargo.toml"],
        ] {
            let argv = ["fjo", "issue", "comment", "4"].iter().chain(args);
            assert!(crate::cli::Cli::try_parse_from(argv).is_err(), "{args:?}");
        }
    }

    #[test]
    fn a_comment_needs_a_text() {
        for args in [
            &["-b", " "][..],
            &["--edit", "10", "-b", ""],
            &["--edit", "10", "--no-input"],
            &["--no-input"],
        ] {
            let argv: Vec<&str> = ["issue", "comment", "4"].iter().chain(args).copied().collect();
            let (ran, _, writes) = run(&argv, forge());
            assert_eq!(ran.expect_err("refused").exit_code(), 2, "{argv:?}");
            assert_eq!(writes.len(), 0, "{argv:?}");
        }
    }

    /// Bug this prevents: `-b draft -e` refused, or the draft dropped; and an edit that starts from
    /// nothing, so that saving it loses the comment.
    #[test]
    fn the_editor_starts_from_the_text_there_is() {
        for (args, method, path, body) in [
            (&["-b", "draft", "-e"][..], "POST", "/4/comments", "edited draft"),
            (&["--edit", "10", "-e"], "PATCH", "/comments/10", "edited c10\nmore"),
            (&["--edit-last", "-b", "draft", "-e"], "PATCH", "/comments/12", "edited draft"),
        ] {
            let fake = Arc::new(forge());
            crate::runtime::testing::configure("editor", "sed -i -e '1s/^/edited /'");
            let argv: Vec<&str> =
                ["issue", "comment", "4", "-R", "o/r"].iter().chain(args).copied().collect();
            t::run_argv(&argv, fake.clone(), t::checkout).unwrap_or_else(|e| panic!("{e:?}"));
            assert_eq!(t::body(&fake, method, &format!("{AT}{path}"))["body"], body, "{argv:?}");
        }
    }

    /// A file goes to the comment, and to an edited one without a new text for it.
    #[test]
    fn files_go_to_the_comment() {
        let dir = tempfile::tempdir().expect("a directory");
        let path = |name: &str| dir.path().join(name).display().to_string();
        let (new, taken, gone) = (path("b.txt"), path("a.txt"), path("gone"));
        std::fs::write(&new, "x").expect("a file");
        std::fs::write(&taken, "x").expect("a file");
        for (args, sent) in [
            (
                &["-b", "x", "--attachment", &new][..],
                &["POST /4/comments", "POST /comments/14/assets"][..],
            ),
            (&["--edit-last", "--attachment", &new], &["POST /comments/12/assets"]),
            // What cannot be attached is found before the comment is written.
            (&["-b", "x", "--attachment", &gone], &[]),
            (&["--edit-last", "-b", "x", "--attachment", &taken], &[]),
        ] {
            let argv: Vec<&str> =
                ["issue", "comment", "4", "--json", "assets"].iter().chain(args).copied().collect();
            let (ran, out, writes) = run(&argv, forge());
            assert_eq!(
                (ran.is_ok(), &writes[..].len()),
                (!sent.is_empty(), &sent.len()),
                "{ran:?}"
            );
            assert_eq!(writes, sent, "{argv:?}");
            assert_eq!(out.contains("b.txt"), !sent.is_empty(), "the new file is reported: {out}");
        }
    }
}
