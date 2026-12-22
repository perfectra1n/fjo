//! What Forgejo did of an edit it answered 200.
//!
//! `PATCH /repos/{owner}/{repo}` passes over a setting it will not change and answers with the
//! repository as it is, as if nothing had been asked: the visibility of a fork, a default branch
//! that is not there, a unit the instance has switched off. So each setting asked for is looked
//! up in the answer. Archiving and marking a template are never passed over (Forgejo does them or
//! fails), and a rename that is not taken is an error of its own.

use forgejo_core::Result;
use forgejo_core::types::RepoSlug;
use forgejo_model::{EditRepoOption, Repository};

use crate::args::MergeStyleUnit;
use crate::cmd::support::steps::{Steps, Undone};
use crate::cmd::support::usage;

/// A new repository that was to be public and is not: with `[repository] FORCE_PRIVATE`, Forgejo
/// makes it private without a word. The other way round does not happen.
pub(super) fn forced_private(private: bool, made: &Repository) -> Option<Undone> {
    (!private && made.private).then(|| Undone {
        doing: "make it public".to_owned(),
        why: usage(
            "it is private: this instance makes every new repository so ([repository] \
             FORCE_PRIVATE), and only an administrator can change it",
        ),
        by: None,
    })
}

/// A setting asked for that the answer has otherwise.
#[derive(Debug, PartialEq, Eq)]
struct Ignored {
    /// `turn the wiki on`.
    doing: String,
    why: String,
}

/// The error for the settings in `asked` that `now`, Forgejo's answer to the edit, has otherwise.
pub(super) fn check(slug: &RepoSlug, asked: &EditRepoOption, now: &Repository) -> Result<()> {
    let (ignored, kept) = compare(asked, now);
    if ignored.is_empty() {
        return Ok(());
    }
    let mut steps = Steps::default();
    steps.done(format!("Forgejo accepted the edit of {slug}"));
    if kept > 0 {
        steps.done("the other settings are as asked");
    }
    let failed = ignored.into_iter().map(|i| (i.doing, usage(i.why))).collect();
    match steps.several(failed, []) {
        Ok(e) => Err(e),
        // Not reached: a step is done.
        Err(failed) => failed.into_iter().next().map_or(Ok(()), |(_, e)| Err(e)),
    }
}

/// The settings in `asked` that `now` has otherwise, and how many it has as asked.
fn compare(asked: &EditRepoOption, now: &Repository) -> (Vec<Ignored>, usize) {
    let mut out = Vec::new();
    let mut kept = 0;
    let mut look = |same: bool, ignored: &dyn Fn() -> Ignored| {
        if same { kept += 1 } else { out.push(ignored()) }
    };

    for (asked, now, what) in [
        (&asked.description, &now.description, "description"),
        (&asked.website, &now.website, "website"),
        (&asked.default_merge_style, &now.default_merge_style, "default merge style"),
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
    if let Some(private) = asked.private {
        let word = |private| if private { "private" } else { "public" };
        look(private == now.private, &|| Ignored {
            doing: format!("make it {}", word(private)),
            why: if now.fork {
                format!(
                    "it is still {}: a fork has the visibility of the repository it was forked \
                     from",
                    word(now.private)
                )
            } else {
                format!("it is still {}", word(now.private))
            },
        });
    }
    for (asked, now, unit) in [
        (asked.has_issues, now.has_issues, "the issue tracker"),
        (asked.has_wiki, now.has_wiki, "the wiki"),
        (asked.has_pull_requests, now.has_pull_requests, "pull requests"),
        (asked.has_actions, now.has_actions, "Forgejo Actions"),
        (asked.has_releases, now.has_releases, "releases"),
        (asked.has_projects, now.has_projects, "project boards"),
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

/// The settings in `asked` that Forgejo takes and never answers with, for a note.
pub(super) fn unconfirmed(asked: &EditRepoOption) -> Option<String> {
    let unseen: Vec<&str> = [
        (asked.allow_manual_merge.is_some(), "whether manually-merged is allowed"),
        (asked.autodetect_manual_merge.is_some(), "whether manual merges are detected"),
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
        t::run_said(&[&["repo", "edit", "o/r"], argv].concat(), &fake, t::checkout)
    }

    /// What `said` names as not done, with why.
    fn ignored(said: &t::Said) -> Vec<(String, String)> {
        let e = said.result.as_ref().expect_err("a setting was passed over");
        assert_eq!(e.exit_code(), 1, "{e}");
        let ErrorKind::PartlyDone { failed, .. } = e.kind() else { panic!("{e:?}") };
        failed.iter().map(|(doing, why)| (doing.clone(), why.reason.clone())).collect()
    }

    /// Bug this prevents: exit 0 for a setting Forgejo passed over, so that a repository meant to
    /// be private stays public and the script that asked goes on.
    #[test]
    fn a_setting_forgejo_passed_over_is_an_error() {
        for (argv, now, doing, why) in [
            (
                &["--visibility", "private"][..],
                serde_json::json!({"fork": true}),
                "make it private",
                "still public: a fork has the visibility of the repository it was forked from",
            ),
            (
                &["--default-branch", "nope"],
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
            let values: Vec<String> = if !arg.get_action().takes_values() {
                vec![String::new()]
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
                    "allow_fast_forward_only_merge": true,
                }))
                .unwrap();
                let seen = compare(&body, &off).0.len() + compare(&body, &on).0.len();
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
