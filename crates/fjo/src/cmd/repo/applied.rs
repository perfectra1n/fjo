//! What Forgejo did of an edit it answered 200.
//!
//! `PATCH /repos/{owner}/{repo}` passes over a setting it will not change and answers with the
//! repository as it is, as if nothing had been asked: a default branch that is not there, a unit the
//! instance has switched off. The visibility of a fork it does worse with: any that is sent gives
//! the fork its base's, so asking for private can publish it ([`super::edit::settle_visibility`]
//! sends none). So each setting asked for is looked
//! up in the answer. Archiving and marking a template are never passed over (Forgejo does them or
//! fails), and a rename that is not taken is an error of its own.

use forgejo_core::Result;
use forgejo_core::error::render::Command;
use forgejo_core::types::RepoSlug;
use forgejo_model::{EditRepoOption, Repository};

use crate::args::{MergeStyleUnit, MirrorInterval};
use crate::cmd::support::steps::{Steps, Undone};
use crate::cmd::support::{command, not_made};

/// A new repository that was to be public and is not: with `[repository] FORCE_PRIVATE`, Forgejo
/// makes it private without a word. The other way round does not happen.
pub(super) fn forced_private(private: bool, made: &Repository) -> Option<Undone> {
    (!private && made.private).then(|| Undone {
        doing: "make it public".to_owned(),
        why: not_made(
            "it is private: this instance makes every new repository so ([repository] \
             FORCE_PRIVATE), and only an administrator can change it",
        )
        .look_with(view(&made.full_name)),
        by: None,
    })
}

fn view(repo: &str) -> Command {
    command("repo view").operand(repo)
}

/// A setting asked for that the answer has otherwise.
#[derive(Debug, PartialEq, Eq)]
struct Ignored {
    /// `turn the wiki on`.
    doing: String,
    why: String,
}

/// The error for the settings in `asked` that `now`, Forgejo's answer to the edit, has otherwise.
/// With `before`, the repository ahead of it where that was read, a visibility nobody asked to
/// change is one of them.
pub(super) fn check(
    slug: &RepoSlug,
    asked: &EditRepoOption,
    before: Option<&Repository>,
    now: &Repository,
) -> Result<()> {
    let (ignored, kept) = compare(asked, before, now);
    if ignored.is_empty() {
        return Ok(());
    }
    let mut steps = Steps::default();
    // What is public can be read by now, so it comes before everything else.
    let published = asked.private.or(before.map(|b| b.private)) == Some(true) && !now.private;
    steps.done(match published {
        true => format!("{slug} is public now, and Forgejo accepted the edit"),
        false => format!("Forgejo accepted the edit of {slug}"),
    });
    if kept > 0 {
        steps.done("the other settings are as asked");
    }
    let failed = ignored
        .into_iter()
        .map(|i| (i.doing, not_made(i.why).look_with(view(&slug.to_string()))))
        .collect();
    match steps.several(failed, []) {
        Ok(e) => Err(e),
        // Not reached: a step is done.
        Err(failed) => failed.into_iter().next().map_or(Ok(()), |(_, e)| Err(e)),
    }
}

/// The settings in `asked` that `now` has otherwise, and how many it has as asked.
fn compare(
    asked: &EditRepoOption,
    before: Option<&Repository>,
    now: &Repository,
) -> (Vec<Ignored>, usize) {
    let mut out = Vec::new();
    let mut kept = 0;
    let mut look = |same: bool, ignored: &dyn Fn() -> Ignored| {
        if same { kept += 1 } else { out.push(ignored()) }
    };

    let word = |private| if private { "private" } else { "public" };
    match (asked.private, before.map(|before| before.private)) {
        (Some(private), before) => look(private == now.private, &|| Ignored {
            doing: format!("make it {}", word(private)),
            why: match before {
                Some(before) if before != now.private => format!("it is {} now", word(now.private)),
                _ => format!("it is still {}", word(now.private)),
            },
        }),
        (None, Some(before)) if before != now.private => look(false, &|| Ignored {
            doing: format!("keep it {}", word(before)),
            why: format!("it is {} now, which was not asked for", word(now.private)),
        }),
        (None, _) => {}
    }
    for (asked, now, what) in [
        (&asked.description, &now.description, "description"),
        (&asked.website, &now.website, "website"),
        (&asked.default_merge_style, &now.default_merge_style, "default merge style"),
        (&asked.default_update_style, &now.default_update_style, "default update style"),
        (&asked.wiki_branch, &now.wiki_branch, "branch of the wiki"),
    ] {
        if let Some(asked) = asked {
            look(asked == now, &|| Ignored {
                doing: format!("set the {what}"),
                why: format!("it is {now:?}"),
            });
        }
    }
    if let Some(branch) = &asked.default_branch {
        look(*branch == now.default_branch, &|| Ignored {
            doing: format!("make {branch} the default branch"),
            why: format!("it is still {}: there is no branch {branch}", now.default_branch),
        });
    }
    for (asked, now, unit) in [
        (asked.has_issues, now.has_issues, "the issue tracker"),
        (asked.has_wiki, now.has_wiki, "the wiki"),
        (asked.has_pull_requests, now.has_pull_requests, "pull requests"),
        (asked.has_actions, now.has_actions, "Forgejo Actions"),
        (asked.has_releases, now.has_releases, "releases"),
        (asked.has_projects, now.has_projects, "project boards"),
        (asked.has_packages, now.has_packages, "packages"),
    ] {
        let word = |on| if on { "on" } else { "off" };
        if let Some(asked) = asked {
            look(asked == now, &|| Ignored {
                doing: format!("turn {unit} {}", word(asked)),
                why: match asked {
                    true => "still off: this instance has it switched off for every repository \
                             ([repository] DISABLED_REPO_UNITS)"
                        .to_owned(),
                    false => "still on".to_owned(),
                },
            });
        }
    }
    if let Some(delete) = asked.default_delete_branch_after_merge {
        let words = |delete| if delete { ("delete", "deleted") } else { ("keep", "kept") };
        look(delete == now.default_delete_branch_after_merge, &|| Ignored {
            doing: format!("{} the branch on merge", words(delete).0),
            why: format!("it is still {}", words(!delete).1),
        });
    }
    for held in held_in_a_unit(asked, now) {
        look(held.is_so, &|| Ignored { doing: held.doing.clone(), why: held.why.clone() });
    }
    for style in MergeStyleUnit::ALL {
        if let (Some(asked), Some(now)) = (style.asked_in(asked), style.allowed_in(now)) {
            let word = |allowed| if allowed { "allow" } else { "disallow" };
            look(asked == now, &|| Ignored {
                doing: format!("{} the merge style {style}", word(asked)),
                why: format!("it is still {}ed", word(now)),
            });
        }
    }
    (out, kept)
}

/// A setting that a unit of the repository, or its mirror, holds.
struct Held {
    is_so: bool,
    /// `let everyone edit the wiki`.
    doing: String,
    why: String,
}

/// The settings of [`super::settings`] in `asked`, each against `now`.
fn held_in_a_unit(asked: &EditRepoOption, now: &Repository) -> Vec<Held> {
    let mut held = Vec::new();
    let tracker = asked.internal_tracker.clone().unwrap_or_default();
    let has = now.internal_tracker.clone().unwrap_or_default();
    for (asked, now, on, off) in [
        (
            asked.allow_rebase_update,
            Some(now.allow_rebase_update),
            "allow an update by rebase",
            "forbid an update by rebase",
        ),
        (
            asked.default_allow_maintainer_edit,
            Some(now.default_allow_maintainer_edit),
            "let maintainers edit by default",
            "keep maintainers from editing by default",
        ),
        (
            asked.ignore_whitespace_conflicts,
            Some(now.ignore_whitespace_conflicts),
            "ignore whitespace conflicts",
            "count whitespace conflicts",
        ),
        (
            asked.globally_editable_wiki,
            Some(now.globally_editable_wiki),
            "let everyone edit the wiki",
            "keep the wiki to those with write access",
        ),
        (
            tracker.enable_time_tracker,
            has.enable_time_tracker,
            "track time on issues",
            "stop tracking time on issues",
        ),
        (
            tracker.allow_only_contributors_to_track_time,
            has.allow_only_contributors_to_track_time,
            "let only contributors track time",
            "let everyone track time",
        ),
        (
            tracker.enable_issue_dependencies,
            has.enable_issue_dependencies,
            "turn dependencies on",
            "turn dependencies off",
        ),
    ] {
        if let Some(asked) = asked {
            held.push(Held {
                is_so: now == Some(asked),
                doing: if asked { on } else { off }.to_owned(),
                why: "Forgejo left it as it was".to_owned(),
            });
        }
    }
    held.extend(outside(asked, now));
    if let Some(every) = &asked.mirror_interval {
        let same = |a: &str, b: &str| {
            let read = |s: &str| s.parse::<MirrorInterval>().ok();
            read(a).is_some() && read(a) == read(b)
        };
        held.push(Held {
            is_so: same(every, &now.mirror_interval),
            doing: "set how often the mirror fetches".to_owned(),
            why: format!("it is {:?}", now.mirror_interval),
        });
    }
    held
}

/// The external tracker and wiki in `asked`, of a tracker only the parts it names.
fn outside(asked: &EditRepoOption, now: &Repository) -> Vec<Held> {
    let mut held = Vec::new();
    let mut look = |what: &str, is_so: bool, there: bool| {
        held.push(Held {
            is_so,
            doing: format!("set the external {what}"),
            why: match there {
                true => "Forgejo has another one".to_owned(),
                false => "there is none: this instance may have it switched off ([repository] \
                          DISABLED_REPO_UNITS)"
                    .to_owned(),
            },
        });
    };
    if let Some(asked) = &asked.external_tracker {
        let has = now.external_tracker.clone().unwrap_or_default();
        let same = |asked: &Option<String>, has: &Option<String>| {
            asked.is_none() || asked.as_deref() == Some(has.as_deref().unwrap_or_default())
        };
        let all = same(&asked.external_tracker_url, &has.external_tracker_url)
            && same(&asked.external_tracker_format, &has.external_tracker_format)
            && same(&asked.external_tracker_style, &has.external_tracker_style)
            && same(&asked.external_tracker_regexp_pattern, &has.external_tracker_regexp_pattern);
        look("tracker", all && now.external_tracker.is_some(), now.external_tracker.is_some());
    }
    if asked.external_wiki.is_some() {
        look("wiki", asked.external_wiki == now.external_wiki, now.external_wiki.is_some());
    }
    held
}

/// The settings in `asked` that Forgejo takes and never answers with, for a note.
pub(super) fn unconfirmed(asked: &EditRepoOption) -> Option<String> {
    let unseen: Vec<&str> = [
        (asked.allow_manual_merge.is_some(), "whether manually-merged is allowed"),
        (asked.autodetect_manual_merge.is_some(), "whether manual merges are detected"),
        (asked.enable_prune.is_some(), "whether the mirror prunes"),
    ]
    .into_iter()
    .filter_map(|(given, what)| given.then_some(what))
    .collect();
    (!unseen.is_empty()).then(|| {
        format!("Forgejo does not say {}, so that cannot be confirmed", unseen.join(" or "))
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use clap::{Args as _, Parser};
    use forgejo_core::ErrorKind;
    use forgejo_core::http::transport::Canned;

    use super::*;
    use crate::cmd::repo::edit;
    use crate::cmd::support::testing as t;

    /// `fjo repo edit o/r <argv>`, with the repository `now` before the edit and after it.
    fn edited(argv: &[&str], now: &serde_json::Value) -> t::Said {
        let mut repo = serde_json::json!({"id": 1, "name": "r", "full_name": "o/r"});
        let fields = now.as_object().unwrap().clone();
        repo.as_object_mut().unwrap().extend(fields);
        let reply = || Canned::json(200, repo.to_string());
        let fake = t::on(t::transport(), "PATCH", "/api/v1/repos/o/r", reply());
        let fake = Arc::new(t::on(fake, "GET", "/api/v1/repos/o/r", reply()));
        t::run_both(&[&["repo", "edit", "o/r"], argv].concat(), &fake, t::checkout)
    }

    /// What `said` names as not done, with why.
    fn ignored(said: &t::Said) -> Vec<(String, String)> {
        let e = said.result.as_ref().expect_err("a setting was passed over");
        assert_eq!(e.exit_code(), 1, "{e}");
        let ErrorKind::PartlyDone { failed, .. } = e.kind() else { panic!("{e:?}") };
        failed.iter().map(|(doing, why)| (doing.clone(), why.reason.clone())).collect()
    }

    /// `fjo repo edit o/r <argv>` on the repository `before`, which Forgejo answers with `after`,
    /// and the body it was sent, if any.
    fn edit_from(
        argv: &[&str],
        before: &serde_json::Value,
        after: &serde_json::Value,
    ) -> (t::Said, Option<serde_json::Value>) {
        let reply = |repo: &serde_json::Value| Canned::json(200, repo.to_string());
        let path = "/api/v1/repos/o/r";
        let fake = t::on(t::transport(), "GET", path, reply(before));
        let fake = Arc::new(t::on(fake, "PATCH", path, reply(after)));
        let said = t::run_both(&[&["repo", "edit", "o/r"], argv].concat(), &fake, t::checkout);
        let sent =
            (!t::calls(&fake, "PATCH", path).is_empty()).then(|| t::body(&fake, "PATCH", path));
        (said, sent)
    }

    fn a_repo(more: serde_json::Value) -> serde_json::Value {
        let mut repo = serde_json::json!({"id": 1, "name": "r", "full_name": "o/r"});
        repo.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        repo
    }

    /// Bug this prevents: `--visibility private` publishing a private fork. Forgejo reads any
    /// visibility sent for a fork as its base's, which is public when only the organization that
    /// owns the base is private.
    #[test]
    fn no_visibility_is_ever_sent_for_a_fork() {
        let parent = serde_json::json!({"full_name": "hidden/r"});
        let fork = |private| {
            a_repo(serde_json::json!({
                "fork": true, "private": private, "parent": parent, "description": "d",
            }))
        };
        for (is, asked) in [(true, "private"), (false, "public")] {
            let argv = ["--visibility", asked, "--description", "d"];
            let (said, sent) = edit_from(&argv, &fork(is), &fork(is));
            said.result.unwrap_or_else(|e| panic!("{asked}: {e}"));
            assert_eq!(sent, Some(serde_json::json!({"description": "d"})), "{asked}");
            // Nothing else to change: nothing is sent.
            let (said, sent) =
                edit_from(&["--visibility", asked, "--json", "private"], &fork(is), &fork(is));
            said.result.unwrap_or_else(|e| panic!("{asked}: {e}"));
            assert_eq!((said.out, sent), (format!("{{\"private\":{is}}}\n"), None), "{asked}");
        }
        for (is, asked) in [(false, "private"), (true, "public")] {
            let argv = ["--visibility", asked, "--description", "d"];
            let (said, sent) = edit_from(&argv, &fork(is), &fork(is));
            let e = said.result.expect_err("a fork has its base's");
            assert_eq!((e.exit_code(), sent), (2, None), "{asked}: {e}");
            assert!(e.to_string().contains("the visibility of its base, hidden/r"), "{e}");
        }
    }

    /// Bug this prevents: every private fork of a repository published with it, unannounced:
    /// Forgejo gives them its new visibility.
    #[test]
    fn a_change_of_visibility_says_what_becomes_of_the_forks() {
        let run = |private: bool, forks: i64, owner: &str, asked: &str| {
            let repo = |private: bool| {
                a_repo(serde_json::json!({
                    "private": private, "forks_count": forks,
                    "owner": {"login": "o", "visibility": owner},
                }))
            };
            let (said, sent) =
                edit_from(&["--visibility", asked], &repo(private), &repo(asked == "private"));
            said.result.unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(sent, Some(serde_json::json!({"private": asked == "private"})));
            said.err
        };
        assert!(run(true, 2, "public", "public").contains("its 2 forks become public with it"));
        assert!(run(false, 1, "public", "private").contains("its 1 fork becomes private with it"));
        assert_eq!(run(true, 0, "public", "public"), "");
        assert_eq!(run(true, 2, "public", "private"), "", "nothing changes");
        // The forks of a private organization's repository stay private.
        assert_eq!(run(true, 2, "private", "public"), "");
    }

    /// Bug this prevents: a repository that became public named after the other settings, or not at
    /// all when no visibility was asked for.
    #[test]
    fn a_repository_that_became_public_is_the_first_thing_said() {
        let private = a_repo(serde_json::json!({
            "private": true, "has_pull_requests": true, "allow_rebase": true,
        }));
        let public = a_repo(serde_json::json!({"has_pull_requests": true, "allow_rebase": true}));
        for (argv, doing) in [
            (&["--visibility", "private", "--enable-wiki"][..], "make it private"),
            (&["--allow-merge-style", "rebase", "--enable-wiki"], "keep it private"),
        ] {
            let (said, _) = edit_from(argv, &private, &public);
            assert_eq!(ignored(&said)[0].0, doing);
            assert!(ignored(&said)[0].1.contains("it is public now"), "{:?}", ignored(&said));
            let e = said.result.unwrap_err().to_string();
            assert!(e.starts_with("o/r is public now"), "{e}");
        }
    }

    /// Bug this prevents: exit 0 for a setting Forgejo passed over, so that the script that asked
    /// goes on as if it were so.
    #[test]
    fn a_setting_forgejo_passed_over_is_an_error() {
        for (argv, now, doing, why) in [
            (
                &["--default-branch", "nope"][..],
                serde_json::json!({"default_branch": "main"}),
                "make nope the default branch",
                "still main: there is no branch nope",
            ),
            (
                &["--enable-projects"],
                serde_json::json!({}),
                "turn project boards on",
                "DISABLED_REPO_UNITS",
            ),
        ] {
            let said = edited(argv, &now);
            let ignored = ignored(&said);
            assert_eq!(ignored.len(), 1, "{ignored:?}");
            assert_eq!(ignored[0].0, doing);
            assert!(ignored[0].1.contains(why), "{ignored:?}");
            assert_eq!(said.out, "");
        }
    }

    /// The rest of the edit is said to be in place, and the document is printed all the same.
    #[test]
    fn what_was_kept_is_told_from_what_was_not() {
        let now = serde_json::json!({"description": "d", "has_wiki": true});
        let argv =
            ["--description", "d", "--enable-wiki", "--enable-actions", "--json", "has_wiki"];
        let said = edited(&argv, &now);
        assert_eq!(said.out, "{\"has_wiki\":true}\n");
        let names: Vec<_> = ignored(&said).into_iter().map(|(doing, _)| doing).collect();
        assert_eq!(names, ["turn Forgejo Actions on"]);
        let Err(e) = said.result else { panic!("an error") };
        let ErrorKind::PartlyDone { done, .. } = e.kind() else { panic!("{e:?}") };
        assert_eq!(*done, ["the other settings are as asked"]);
    }

    /// Bug this prevents: a new setting of `repo edit` that nobody compares. Each flag there is,
    /// given on its own, is either looked up in the answer or named as one that cannot be.
    #[test]
    fn every_setting_is_compared_or_named_as_unconfirmed() {
        #[derive(Parser)]
        struct Harness {
            #[command(flatten)]
            args: edit::Args,
        }
        let cmd = edit::Args::augment_args(clap::Command::new("fjo"));
        let mut checked = 0;
        for arg in cmd.get_arguments().filter(|a| !a.is_positional()) {
            let flag = format!("--{}", arg.get_long().unwrap());
            // No setting: the answer to a question.
            if flag == "--yes" {
                continue;
            }
            let values: Vec<String> = if !arg.get_action().takes_values() {
                vec![String::new()]
            } else if flag == "--mirror-interval" {
                vec!["8h".to_owned()]
            } else if arg.get_possible_values().is_empty() {
                vec!["x".to_owned()]
            } else {
                arg.get_possible_values().iter().map(|v| v.get_name().to_owned()).collect()
            };
            for value in values {
                let mut argv = vec!["fjo", flag.as_str()];
                argv.extend((!value.is_empty()).then_some(value.as_str()));
                let body = edit::build(&Harness::try_parse_from(&argv).unwrap().args).unwrap();
                // Every switch off, and every switch on: one of the two is not as asked.
                let off = Repository::default();
                let on: Repository = serde_json::from_value(serde_json::json!({
                    "private": true, "template": true, "has_issues": true, "has_wiki": true,
                    "has_pull_requests": true, "has_actions": true, "has_releases": true,
                    "has_projects": true, "default_delete_branch_after_merge": true,
                    "allow_merge_commits": true, "allow_rebase": true,
                    "allow_rebase_explicit": true, "allow_squash_merge": true,
                    "allow_fast_forward_only_merge": true, "has_packages": true,
                    "allow_rebase_update": true, "default_allow_maintainer_edit": true,
                    "ignore_whitespace_conflicts": true, "globally_editable_wiki": true,
                    "internal_tracker": {
                        "enable_time_tracker": true, "enable_issue_dependencies": true,
                        "allow_only_contributors_to_track_time": true,
                    },
                }))
                .unwrap();
                let seen = compare(&body, None, &off).0.len() + compare(&body, None, &on).0.len();
                // Forgejo sets it or fails: see the module's doc.
                let certain = body.template.is_some();
                let named = unconfirmed(&body).is_some();
                assert!(seen > 0 || named || certain, "{argv:?} is not compared");
                assert!(!(seen > 0 && named), "{argv:?} is compared, and said not to be");
                checked += 1;
            }
        }
        assert!(checked > 30, "{checked}");
    }
}
