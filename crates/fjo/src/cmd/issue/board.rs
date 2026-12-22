//! The project board an issue or pull request is on, for `create` and `edit` of both.
//!
//! Forgejo has no API for boards, so putting an issue on one goes through the route its web
//! interface uses, with a web session, once the issue exists. The board is found before anything
//! is written. An issue is on one board at most: putting it on a second takes it off the first.

use clap::Args as ClapArgs;
use forgejo_core::error::Result;
use forgejo_core::types::RepoSlug;
use forgejo_core::types::ids::{IssueId, IssueIndex, ProjectId};

use super::meta::Rest;
use crate::cmd::project::ops as project;
use crate::cmd::support;
use crate::runtime::Runtime;

/// `-p/--project` on `edit`, or its removal.
#[derive(Debug, Default, ClapArgs)]
pub struct BoardEdit {
    /// Put it on this project board, by title, and take it off the one it is on
    #[arg(short = 'p', long, value_name = "TITLE")]
    pub project: Option<String>,

    /// Take it off its project board
    #[arg(long, conflicts_with = "project")]
    pub remove_project: bool,
}

impl BoardEdit {
    pub fn is_empty(&self) -> bool {
        self.project.is_none() && !self.remove_project
    }
}

/// Where an issue goes, its board found.
#[derive(Debug, PartialEq, Eq)]
pub enum Move {
    On {
        id: ProjectId,
        title: String,
        /// `owner/name` or `owner`.
        whose: String,
    },
    Off,
}

impl Move {
    /// The board called `title`: one of `slug`'s, or else one of its owner's.
    pub async fn onto(rt: &mut Runtime, slug: &RepoSlug, title: &str) -> Result<Self> {
        crate::web::require_session(rt)?;
        let (board, whose) = project::for_issues_of(rt, slug, title).await?;
        Ok(Self::On { id: board.id, title: board.title, whose })
    }

    /// What the flags of an `edit` ask for.
    pub async fn asked(
        rt: &mut Runtime,
        slug: &RepoSlug,
        edit: &BoardEdit,
    ) -> Result<Option<Self>> {
        match &edit.project {
            Some(title) => Self::onto(rt, slug, title).await.map(Some),
            None if edit.remove_project => {
                crate::web::require_session(rt)?;
                Ok(Some(Self::Off))
            }
            None => Ok(None),
        }
    }

    /// Make it for issue `this`, whose database id is `id`, as a step of `rest`.
    pub async fn write(
        &self,
        rt: &mut Runtime,
        slug: &RepoSlug,
        (this, id): (IssueIndex, IssueId),
        rest: &mut Rest,
    ) -> Result<()> {
        let (board, step, done) = match self {
            Self::On { id, title, whose } => (
                Some(*id),
                format!("put #{this} on board {title:?}"),
                format!("#{this} was put on board {title:?} of {whose} (id {id})"),
            ),
            Self::Off => (
                None,
                format!("take #{this} off its board"),
                format!("#{this} was taken off its board"),
            ),
        };
        match project::assign_cards(rt, slug, board, &[id]).await {
            Ok(()) => {
                match self {
                    // Which one, to a script too: the title may be that of several, or differ in case.
                    Self::On { .. } => support::warn(&done),
                    Self::Off => support::note(rt.term(), &done),
                }
                rest.done(done);
            }
            Err(e) => rest.failed(step, e, |cmd| self.flag(cmd))?,
        }
        Ok(())
    }

    /// `cmd`, an `edit`, with the flag that asks for it.
    pub fn flag(
        &self,
        cmd: forgejo_core::error::render::Command,
    ) -> forgejo_core::error::render::Command {
        match self {
            Self::On { title, .. } => cmd.flag_value("--project", title),
            Self::Off => cmd.flag("--remove-project"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing as t;

    fn boards(base: &str, there: &[(i64, &str)]) -> Canned {
        let card = |(id, title): &(i64, &str)| {
            format!(
                r#"<li class="milestone-card"><a class="muted tw-break-anywhere" href="/{base}/projects/{id}">{title}</a></li>"#
            )
        };
        let cards: String = there.iter().map(card).collect();
        Canned::html(200, format!(r#"<div class="milestone-list">{cards}</div>"#))
    }

    /// `o/r` has the open boards Roadmap (1) and two called Twice, and the closed Old (4) and
    /// ROADMAP (5); `o` has Roadmap (8), Ours (9), twice (10) and old (11). Issue 5 is database id 50, and pull request 6 is issue id 61.
    fn server() -> FakeTransport {
        beside(t::transport())
    }

    /// The same, but for the routes `fake` has already.
    fn beside(fake: FakeTransport) -> FakeTransport {
        let fake = t::on_fn(fake, "GET", "/o/r/projects", |c| {
            match (c.query_param("state"), c.query_param("page")) {
                (Some("open"), Some("1")) => {
                    boards("o/r", &[(1, "Roadmap"), (2, "Twice"), (3, "Twice")])
                }
                (Some("closed"), Some("1")) => boards("o/r", &[(4, "Old"), (5, "ROADMAP")]),
                _ => boards("o/r", &[]),
            }
        });
        let fake = t::on_fn(fake, "GET", "/o/-/projects", |c| {
            match (c.query_param("state"), c.query_param("page")) {
                (Some("open"), Some("1")) => {
                    boards("o/-", &[(8, "Roadmap"), (9, "Ours"), (10, "twice"), (11, "old")])
                }
                _ => boards("o/-", &[]),
            }
        });
        let issue = |n: i64, id: i64| {
            Canned::json(200, format!(r#"{{"id":{id},"number":{n},"title":"T","state":"open"}}"#))
        };
        // A page of the web that is not there makes fjo ask whether its session still holds.
        let signed_in = Canned::new(303)
            .with_header("location", "/")
            .with_header("set-cookie", "session=fresh; Path=/");
        let fake = t::on(fake, "GET", "/user/login", signed_in);
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/issues/5", issue(5, 50));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/issues/6", issue(6, 61));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls/6", issue(6, 60));
        t::on(fake, "POST", "/o/r/issues/projects", Canned::json(200, r#"{"ok":true}"#))
    }

    /// `fjo <argv> -R o/r`, and `id body` of each board write.
    fn run(argv: &[&str], fake: FakeTransport) -> (Result<()>, Vec<String>) {
        let fake = Arc::new(fake);
        let argv: Vec<&str> = argv.iter().copied().chain(["-R", "o/r"]).collect();
        let ran = t::run_argv(&argv, fake.clone(), t::checkout);
        let writes = t::calls(&fake, "POST", "/o/r/issues/projects");
        let sent = writes.iter().map(|c| format!("{} {}", c.query, c.body_str()));
        (ran, sent.collect())
    }

    /// Bug this prevents: an issue put on `Roadmap` when there is a closed board called `roadmap` as
    /// was typed; an issue put on the owner's board while the repository has one of that
    /// name, or a board of the owner's that cannot be named; and the id of a pull request sent for
    /// the issue it is, which is another issue's.
    #[test]
    fn a_board_is_the_repositorys_or_else_the_owners() {
        for (argv, sent) in [
            (["issue", "edit", "5", "-p", "Roadmap"], "id=1 issue_ids=50"),
            // An exact title first, closed or the owner's as it may be, and then ignoring case.
            (["issue", "edit", "5", "-p", "ROADMAP"], "id=5 issue_ids=50"),
            (["issue", "edit", "5", "-p", "twice"], "id=10 issue_ids=50"),
            (["issue", "edit", "5", "-p", "old"], "id=11 issue_ids=50"),
            (["issue", "edit", "5", "-p", "OLD"], "id=4 issue_ids=50"),
            (["issue", "edit", "5", "-p", "Old"], "id=4 issue_ids=50"),
            (["issue", "edit", "5", "-p", "Ours"], "id=9 issue_ids=50"),
            (["pr", "edit", "6", "-p", "Ours"], "id=9 issue_ids=61"),
        ] {
            let (ran, wrote) = run(&argv, server());
            ran.unwrap_or_else(|e| panic!("{argv:?}: {e:?}"));
            assert_eq!(wrote, [sent], "{argv:?}");
        }
        let (ran, wrote) = run(&["issue", "edit", "5", "--remove-project"], server());
        ran.unwrap();
        assert_eq!(wrote, ["id=0 issue_ids=50"]);
    }

    /// Bug this prevents: a script not told which board of that name, up to its case, was taken.
    #[test]
    fn the_board_is_named_to_a_script_too() {
        let argv = ["issue", "edit", "5", "-p", "Ours", "-R", "o/r"];
        let said = t::run_both(&argv, &Arc::new(server()), t::checkout);
        said.result.expect("put there");
        assert_eq!(said.err, "#5 was put on board \"Ours\" of o (id 9)\n");
    }

    /// Bug this prevents: an issue created, and then no board to put it on.
    #[test]
    fn a_board_that_is_not_there_is_refused_before_anything_is_written() {
        for (title, says) in
            [("Nope", "no board of o/r or of o"), ("Twice", "ids 2, 3"), ("roadmap", "ids 1, 5")]
        {
            for argv in [
                &["issue", "create", "--title", "T", "-b", "x", "-p", title][..],
                &["issue", "edit", "5", "--title", "N", "-p", title],
                &["pr", "create", "-B", "main", "-H", "x", "--title", "T", "-b", "", "-p", title],
                &["pr", "edit", "6", "--title", "N", "-p", title],
            ] {
                let (ran, _) = run(argv, server());
                let e = ran.expect_err("refused");
                assert_eq!(e.exit_code(), 2, "{argv:?}: {e:?}");
                assert!(e.to_string().contains(says), "{argv:?}: {e}");
            }
        }
    }

    /// Bug this prevents: nothing on stdout for a pull request that is open and got no board.
    #[test]
    fn a_pull_request_is_printed_when_its_board_is_refused() {
        let refused = Canned::html(400, "<p>no</p>");
        let fake = beside(t::on(t::transport(), "POST", "/o/r/issues/projects", refused));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls", t::one_page("[]"));
        let pr = r#"{"id":60,"number":6,"html_url":"https://forge.test/o/r/pulls/6"}"#;
        let fake = t::on(fake, "POST", "/api/v1/repos/o/r/pulls", Canned::json(201, pr));
        let argv = "pr create -B main -H x --title T --body= -p Ours -R o/r";
        let argv: Vec<&str> = argv.split(' ').collect();
        let said = t::run_both(&argv, &Arc::new(fake), t::checkout);
        said.result.expect_err("the board was refused");
        assert_eq!(said.out, "https://forge.test/o/r/pulls/6\n");
    }

    /// A repository without boards of its own leaves the owner's, and one that cannot be read is
    /// not one without the board.
    #[test]
    fn boards_that_cannot_be_read_are_named() {
        let none = || Canned::html(404, "<p>no</p>");
        let off = |path: &str| beside(t::on(t::transport(), "GET", path, none()));
        let (ran, wrote) = run(&["issue", "edit", "5", "-p", "Ours"], off("/o/r/projects"));
        ran.unwrap();
        assert_eq!(wrote, ["id=9 issue_ids=50"]);
        let (ran, _) = run(&["issue", "edit", "5", "-p", "Ours"], off("/o/-/projects"));
        let said = ran.expect_err("not found").to_string();
        assert!(said.contains("boards of o could not be read"), "{said}");
    }
}
