//! What happened on an issue or a pull request, in order: `fjo issue timeline` and `fjo pr
//! timeline`.
//!
//! Forgejo keeps both under the issue route, a pull request by its number. Each event is one row:
//! when, who, and a sentence made of its `type` and the fields that type fills in. The machine
//! output is the API's own documents.
//!
//! # Asked for whole
//!
//! The route pages when it is given a `page`, and then leaves out what the reader may not see
//! *after* it cut the page, and sends the number that is left as `x-total-count`
//! (`ListIssueCommentsAndTimeline` in `routers/api/v1/repo/issue_comment.go`). A walk over the
//! pages reads that as the size of the collection and ends after the first. Without a `page` the
//! answer is the whole timeline, so that is the request, and `--limit` and `--page` cut it here.

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_client::query::IssueGetCommentsAndTimelineQuery;
use forgejo_core::error::Result;
use forgejo_core::http::Paging;
use forgejo_core::types::RepoSlug;
use forgejo_core::types::ids::IssueIndex;
use forgejo_model::{Issue, TimelineComment};

use crate::args::{EndBound, TimeBound, check_window};
use crate::cmd::support::render::{self, Blank};
use crate::cmd::support::{Emit, Window};
use crate::global::GlobalOpts;
use crate::output::Table;

/// The window of `issue timeline` and `pr timeline`.
#[derive(Debug, Default, ClapArgs)]
pub struct Opts {
    /// Only what was added or edited since: a date, an RFC 3339 instant, or a duration ago (7d)
    #[arg(long, value_name = "WHEN")]
    pub since: Option<TimeBound>,

    /// Only what was last edited before: a date (that day included), an instant, or a duration ago
    #[arg(long, value_name = "WHEN")]
    pub until: Option<EndBound>,
}

/// Print the timeline of issue or pull request `n`.
pub async fn show(
    api: &Api,
    slug: &RepoSlug,
    n: IssueIndex,
    opts: &Opts,
    globals: &GlobalOpts,
    emit: &mut Emit,
) -> Result<()> {
    check_window(opts.since.as_ref(), opts.until.as_ref())?;
    let mut query = IssueGetCommentsAndTimelineQuery::default();
    if let Some(since) = opts.since {
        query = query.with_since(since.0);
    }
    if let Some(until) = opts.until {
        query = query.with_before(until.0);
    }
    let issue = api.issue();
    let all = issue.get_comments_and_timeline_page(
        &slug.owner,
        &slug.name,
        n.get(),
        &query,
        Paging::default(),
    );
    let (events, _) = all.await?;
    let fetched = Window::whole(globals).of_whole(events);
    let noun = format!("events on #{n}");
    let events = &fetched.items;
    emit.list(events, fetched.counted(&noun), |table| rows(table, events, slug))
}

/// One row per event, oldest first, as the server orders them. An issue of `here`, the repository
/// the timeline is of, is `#N` alone.
fn rows(table: &mut Table, events: &[TimelineComment], here: &RepoSlug) {
    table.headers(["WHEN", "WHO", "EVENT"]);
    for event in events {
        table.row([
            render::ago(event.created_at.as_ref(), Blank::EmDash),
            render::dash(event.user.as_ref().map_or("", |u| u.login.as_str())),
            sentence(event, here),
        ]);
    }
}

/// `closed this`, `added label bug`, `referenced this from #12`. A `type` of a newer server is
/// shown as it is.
fn sentence(event: &TimelineComment, here: &RepoSlug) -> String {
    let body = event.body.trim();
    let more = |said: &str| format!("{said} {body}").trim_end().to_owned();
    let said = match event.r#type.as_str() {
        "comment" => "commented",
        "close" => "closed this",
        "reopen" => "reopened this",
        // "1" is the body of one that was added.
        "label" => {
            let name = event.label.as_ref().map_or("that is gone", |l| l.name.as_str());
            return format!("{} label {name}", if body == "1" { "added" } else { "removed" });
        }
        "milestone" => return milestone(event),
        "assignees" if event.removed_assignee => return format!("unassigned {}", whom(event)),
        "assignees" => return format!("assigned {}", whom(event)),
        "change_title" => {
            return format!(
                "changed the title from \"{}\" to \"{}\"",
                event.old_title, event.new_title
            );
        }
        "issue_ref" | "comment_ref" | "pull_ref" => {
            let from = numbered(event.ref_issue.as_ref(), here);
            return match event.ref_action.as_str() {
                action @ ("closes" | "reopens") => {
                    format!("referenced this from {from}, which {action} it")
                }
                _ => format!("referenced this from {from}"),
            };
        }
        "commit_ref" => {
            let commit: String = event.ref_commit_sha.chars().take(10).collect();
            return format!("referenced this in commit {commit}");
        }
        "change_issue_ref" => return changed("the branch", &event.old_ref, &event.new_ref),
        "lock" if body.is_empty() => "locked this",
        "lock" => return format!("locked this: {body}"),
        "unlock" => "unlocked this",
        "pin" => "pinned this",
        "unpin" => "unpinned this",
        "added_deadline" => return more("set the due date to"),
        "modified_deadline" => {
            let (new, old) = body.split_once('|').unwrap_or((body, ""));
            return changed("the due date", old, new);
        }
        "removed_deadline" => return more("removed the due date"),
        "add_dependency" => {
            let on = numbered(event.dependent_issue.as_ref(), here);
            return format!("added a dependency on {on}");
        }
        "remove_dependency" => {
            let on = numbered(event.dependent_issue.as_ref(), here);
            return format!("removed the dependency on {on}");
        }
        "project" if event.project_id > 0 => {
            return format!("added this to project {}", event.project_id);
        }
        "project" => return format!("removed this from project {}", event.old_project_id),
        // Forgejo writes the first. Its source says that the name should be the second.
        "project_board" | "project_column" => "moved this to another column",
        "start_tracking" => "started working on this",
        "stop_tracking" => return more("stopped working on this after"),
        "cancel_tracking" => "cancelled the running stopwatch",
        "add_time_manual" => return more("added spent time:"),
        "delete_time_manual" => return more("deleted spent time:"),
        "review" => "reviewed this",
        "review_request" if event.removed_assignee => {
            return format!("withdrew the review request for {}", whom(event));
        }
        "review_request" => return format!("requested a review from {}", whom(event)),
        "dismiss_review" => "dismissed a review",
        "code" => "commented on the code",
        "merge_pull" => "merged this",
        "pull_push" => return pushed(body),
        "change_target_branch" => {
            return changed("the target branch", &event.old_ref, &event.new_ref);
        }
        "delete_branch" => return format!("deleted branch {}", event.old_ref),
        "pull_scheduled_merge" => "scheduled this to merge when the checks pass",
        "pull_cancel_scheduled_merge" => "cancelled the scheduled merge",
        other => other,
    };
    said.to_owned()
}

fn milestone(event: &TimelineComment) -> String {
    match (&event.old_milestone, &event.milestone) {
        (Some(old), Some(new)) => {
            format!("moved this from milestone {} to {}", old.title, new.title)
        }
        (None, Some(new)) => format!("added this to milestone {}", new.title),
        (Some(old), None) => format!("removed this from milestone {}", old.title),
        // Deleted since.
        (None, None) => "changed the milestone".to_owned(),
    }
}

/// Whom an assignment or a review request names.
fn whom(event: &TimelineComment) -> String {
    match (&event.assignee, &event.assignee_team) {
        (Some(user), _) => user.login.clone(),
        (None, Some(team)) => format!("team {}", team.name),
        (None, None) => "somebody whose account is gone".to_owned(),
    }
}

/// What the body of a push says: `{"is_force_push":false,"commit_ids":["…"]}`, where a forced one
/// names the commit before and the one after.
fn pushed(body: &str) -> String {
    #[derive(serde::Deserialize)]
    struct Push {
        #[serde(default)]
        is_force_push: bool,
        #[serde(default)]
        commit_ids: Option<Vec<String>>,
    }
    let Ok(push) = serde_json::from_str::<Push>(body) else { return "pushed commits".to_owned() };
    match (push.is_force_push, push.commit_ids.map_or(0, |ids| ids.len())) {
        (true, _) => "force-pushed the branch".to_owned(),
        (false, 0) => "pushed commits".to_owned(),
        (false, 1) => "pushed 1 commit".to_owned(),
        (false, n) => format!("pushed {n} commits"),
    }
}

/// `#12` for an issue of `here`, and `owner/name#12` for any other.
fn numbered(issue: Option<&Issue>, here: &RepoSlug) -> String {
    let Some(issue) = issue else { return "an issue that is gone".to_owned() };
    let repo = issue.repository.as_ref().map_or("", |r| r.full_name.as_str());
    let elsewhere = if here.is_full_name(repo) { "" } else { repo };
    format!("{elsewhere}#{}", issue.number)
}

/// `changed the branch from a to b`, where either may be nothing.
fn changed(what: &str, old: &str, new: &str) -> String {
    match (old, new) {
        ("", new) => format!("set {what} to {new}"),
        (old, "") => format!("removed {what} {old}"),
        (old, new) => format!("changed {what} from {old} to {new}"),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;
    use serde_json::json;

    use super::*;
    use crate::cmd::support::testing as t;

    const AT: &str = "/api/v1/repos/o/r/issues/4/timeline";

    fn said(event: serde_json::Value) -> String {
        let event = serde_json::from_value(event).expect("a timeline event");
        sentence(&event, &RepoSlug::new("o", "r"))
    }

    /// Bug this prevents: an event shown as the server's word for it. These are all of Forgejo's
    /// (`commentStrings` in its `models/issues/comment.go`) but `action_aggregator`, which it
    /// makes for its own pages and never stores.
    #[test]
    fn every_event_of_forgejos_has_a_sentence() {
        for kind in "comment reopen close issue_ref commit_ref comment_ref pull_ref label \
                     milestone assignees change_title delete_branch start_tracking stop_tracking \
                     add_time_manual cancel_tracking added_deadline modified_deadline \
                     removed_deadline add_dependency remove_dependency code review lock unlock \
                     change_target_branch delete_time_manual review_request merge_pull pull_push \
                     project project_board project_column dismiss_review change_issue_ref \
                     pull_scheduled_merge pull_cancel_scheduled_merge pin unpin"
            .split_whitespace()
        {
            assert_ne!(said(json!({"type": kind})), kind);
        }
        assert_eq!(said(json!({"type": "hologram"})), "hologram");
    }

    #[test]
    fn a_sentence_reads_what_its_event_fills_in() {
        for (event, want) in [
            (json!({"type": "label", "body": "1", "label": {"name": "bug"}}), "added label bug"),
            (json!({"type": "label", "label": {"name": "bug"}}), "removed label bug"),
            (
                json!({"type": "milestone", "old_milestone": {"title": "1.0"},
                    "milestone": {"title": "1.1"}}),
                "moved this from milestone 1.0 to 1.1",
            ),
            (
                json!({"type": "issue_ref", "ref_action": "none",
                    "ref_issue": {"number": 12, "repository": {"full_name": "o/other"}}}),
                "referenced this from o/other#12",
            ),
            (
                json!({"type": "pull_ref", "ref_action": "closes",
                    "ref_issue": {"number": 7, "repository": {"full_name": "O/R"}}}),
                "referenced this from #7, which closes it",
            ),
            (
                json!({"type": "add_dependency",
                    "dependent_issue": {"number": 3, "repository": {"full_name": "o/r"}}}),
                "added a dependency on #3",
            ),
            (
                json!({"type": "modified_deadline", "body": "2026-12-31|2026-11-30"}),
                "changed the due date from 2026-11-30 to 2026-12-31",
            ),
            (json!({"type": "change_issue_ref", "new_ref": "dev"}), "set the branch to dev"),
            (json!({"type": "lock", "body": "Resolved"}), "locked this: Resolved"),
            (
                json!({"type": "assignees", "removed_assignee": true, "assignee": {"login": "bob"}}),
                "unassigned bob",
            ),
            (
                json!({"type": "pull_push", "body": r#"{"is_force_push":false,"commit_ids":["a","b"]}"#}),
                "pushed 2 commits",
            ),
            (
                json!({"type": "pull_push", "body": r#"{"is_force_push":true,"commit_ids":["a","b"]}"#}),
                "force-pushed the branch",
            ),
        ] {
            assert_eq!(said(event), want);
        }
    }

    /// Bug this prevents: a timeline of 90 events shown as its first 50. Forgejo sends the number
    /// of events on the page as the total, so a walk ends after the first page; it is asked for
    /// no page, and answers with all of them.
    #[test]
    fn the_whole_timeline_is_one_request_without_a_page() {
        let events: Vec<_> = (1..=90).map(|id| json!({"id": id, "type": "pin"})).collect();
        let events = serde_json::Value::from(events);
        let fake = t::on_fn(t::transport(), "GET", AT, move |c| {
            let paged = c.query_param("page").is_some() || c.query_param("limit").is_some();
            let first = serde_json::Value::from(events.as_array().unwrap()[..50].to_vec());
            let (page, n) = if paged { (&first, "50") } else { (&events, "90") };
            Canned::json(200, page.to_string()).with_header("x-total-count", n)
        });
        let fake = Arc::new(fake);
        let ids = |more: &[&str]| {
            let argv = [&["issue", "timeline", "4", "-R", "o/r", "--jq", ".[].id"], more].concat();
            let (result, out) = t::run_captured(&argv, fake.clone(), t::checkout);
            result.unwrap();
            let ids: Vec<usize> = out.lines().map(|l| l.parse().unwrap()).collect();
            (ids.len(), ids.first().copied())
        };
        assert_eq!(ids(&[]), (90, Some(1)));
        assert_eq!(ids(&["-L", "5"]), (5, Some(1)));
        assert_eq!(ids(&["-L", "40", "--page", "3"]), (10, Some(81)));
    }

    #[test]
    fn both_timelines_print_a_table_or_the_documents() {
        let events = json!([
            {"id": 1, "type": "comment", "body": "hi", "user": {"login": "ann"}},
            {"id": 2, "type": "label", "body": "1", "label": {"name": "bug"}, "user": {"login": "bob"}},
            {"id": 3, "type": "close", "user": {"login": "ann"}},
        ]);
        let fake = t::on(t::transport(), "GET", AT, Canned::json(200, events.to_string()));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/issues/9/timeline", {
            // Nothing the reader may see.
            Canned::json(200, "null")
        });
        let pr = r#"{"id":40,"number":4,"title":"T","state":"open"}"#;
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls/4", Canned::json(200, pr));
        insta::assert_snapshot!(t::output_report(
            &[
                &["issue", "timeline", "4", "-R", "o/r"],
                &["issue", "timeline", "4", "-R", "o/r", "--json", "id,type"],
                &["issue", "timeline", "4", "-R", "o/r", "-L", "2"],
                &["issue", "timeline", "9", "-R", "o/r"],
                &["issue", "timeline", "9", "-R", "o/r", "--json", "id"],
                &["pr", "timeline", "4", "-R", "o/r"],
            ],
            &Arc::new(fake),
            t::checkout,
        ));
    }

    #[test]
    fn the_window_is_sent_as_instants_and_a_reversed_one_is_not() {
        let fake = Arc::new(t::on(t::transport(), "GET", AT, Canned::json(200, "[]")));
        let run = |since: &str, until: &str| {
            let argv = ["issue", "timeline", "4", "-R", "o/r", "--since", since, "--until", until];
            t::run_argv(&argv, fake.clone(), t::checkout)
        };
        run("2026-01-02T03:04:05Z", "2026-01-03T00:00:00Z").unwrap();
        let sent = t::calls(&fake, "GET", AT);
        assert!(sent[0].query.contains("since=2026-01-02T03%3A04%3A05Z"), "{}", sent[0].query);
        assert!(sent[0].query.contains("before=2026-01-03T00%3A00%3A00Z"), "{}", sent[0].query);
        assert_eq!(run("2026-01-03", "2026-01-02").unwrap_err().exit_code(), 2);
        assert_eq!(t::calls(&fake, "GET", AT).len(), 1);
    }
}
