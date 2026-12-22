//! The settings of `fjo repo edit` that Forgejo keeps inside one of a repository's units (the
//! issue tracker, the wiki, pull requests) or in its mirror.
//!
//! `PATCH /repos/{owner}/{repo}` drops such a setting without a word when what holds it is off, is
//! another kind (an external tracker has no time tracking), or is not there (a repository that is
//! no mirror). It also replaces the settings of a tracker as a whole. So the repository is read
//! first: a setting that would be dropped is refused, and the ones not named are sent as they are.

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::error::{Error, ErrorKind, Result};
use forgejo_core::http::redact;
use forgejo_core::types::RepoSlug;
use forgejo_model::{EditRepoOption, ExternalTracker, ExternalWiki, InternalTracker, Repository};

use crate::args::{MirrorInterval, YesArg};
use crate::cmd::pr::update::UpdateStyle;
use crate::cmd::support::{self, usage};
use crate::cmd::wiki::clone::has_pages;

/// How an external tracker writes the number of an issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum TrackerStyle {
    Numeric,
    Alphanumeric,
    Regexp,
}

impl TrackerStyle {
    fn as_str(self) -> &'static str {
        match self {
            Self::Numeric => "numeric",
            Self::Alphanumeric => "alphanumeric",
            Self::Regexp => "regexp",
        }
    }
}

#[derive(Debug, Default, ClapArgs)]
pub struct Settings {
    /// Turn the package registry on
    #[arg(long, conflicts_with = "disable_packages")]
    pub enable_packages: bool,
    /// Turn the package registry off
    #[arg(long)]
    pub disable_packages: bool,

    /// How a pull request is brought up to date with its base by default
    #[arg(long, value_name = "STYLE", value_enum)]
    pub default_update_style: Option<UpdateStyle>,

    /// Allow bringing a pull request up to date by a rebase
    #[arg(long, conflicts_with = "disallow_rebase_update")]
    pub allow_rebase_update: bool,
    /// Forbid bringing a pull request up to date by a rebase
    #[arg(long)]
    pub disallow_rebase_update: bool,

    /// Let maintainers push to the head branch of a pull request made on the web page, by default
    #[arg(long, conflicts_with = "no_default_allow_maintainer_edit")]
    pub default_allow_maintainer_edit: bool,
    /// Keep maintainers from pushing to the head branch of a pull request made on the web page, by
    /// default
    #[arg(long)]
    pub no_default_allow_maintainer_edit: bool,

    /// Do not count a difference in whitespace as a merge conflict
    #[arg(long, conflicts_with = "no_ignore_whitespace_conflicts")]
    pub ignore_whitespace_conflicts: bool,
    /// Count a difference in whitespace as a merge conflict
    #[arg(long)]
    pub no_ignore_whitespace_conflicts: bool,

    /// Track time on issues
    #[arg(long, conflicts_with_all = ["disable_time_tracking", "disable_issues"])]
    pub enable_time_tracking: bool,
    /// Stop tracking time on issues
    #[arg(long, conflicts_with = "disable_issues")]
    pub disable_time_tracking: bool,

    /// Let only contributors track time
    #[arg(long, conflicts_with_all = ["no_restrict_time_tracking", "disable_issues"])]
    pub restrict_time_tracking: bool,
    /// Let everyone who can see an issue track time on it
    #[arg(long, conflicts_with = "disable_issues")]
    pub no_restrict_time_tracking: bool,

    /// Let issues and pull requests depend on others
    #[arg(long, conflicts_with_all = ["disable_dependencies", "disable_issues"])]
    pub enable_dependencies: bool,
    /// Take the dependencies of issues and pull requests away
    #[arg(long, conflicts_with = "disable_issues")]
    pub disable_dependencies: bool,

    /// Link to the issue tracker at URL in place of the built-in one, which --enable-issues
    /// brings back
    #[arg(long, value_name = "URL", conflicts_with_all = INTERNAL)]
    pub external_tracker: Option<String>,
    /// The address of one external issue, with {user}, {repo} and {index} for its parts
    #[arg(long, value_name = "FORMAT", conflicts_with_all = INTERNAL)]
    pub external_tracker_format: Option<String>,
    /// How the external tracker numbers its issues: 123, ABC-123, or as a pattern says
    #[arg(long, value_name = "STYLE", value_enum, conflicts_with_all = INTERNAL)]
    pub external_tracker_style: Option<TrackerStyle>,
    /// What an external issue looks like in a text; its first group is the {index}
    #[arg(long, value_name = "REGEXP", conflicts_with_all = INTERNAL)]
    pub external_tracker_pattern: Option<String>,

    /// Link to the wiki at URL in place of the built-in one, which --enable-wiki brings back
    #[arg(long, value_name = "URL", conflicts_with_all = ["enable_wiki", "disable_wiki"])]
    pub external_wiki: Option<String>,

    /// Let everyone who is signed in edit the wiki
    #[arg(
        long,
        conflicts_with_all = ["no_globally_editable_wiki", "external_wiki", "disable_wiki"]
    )]
    pub globally_editable_wiki: bool,
    /// Let only those with write access edit the wiki
    #[arg(long, conflicts_with_all = ["external_wiki", "disable_wiki"])]
    pub no_globally_editable_wiki: bool,

    /// Rename the branch the wiki is kept on
    ///
    /// Forgejo then points the HEAD of the repository itself at that branch too, so this
    /// asks first when that would change what a new clone checks out. A wiki that has a branch of
    /// that name already shows that one, and nothing is renamed.
    #[arg(long, value_name = "BRANCH", value_parser = crate::args::ref_name)]
    pub wiki_branch: Option<String>,

    /// How often a mirror fetches, such as 8h; 0 for only when asked
    #[arg(long, value_name = "DURATION")]
    pub mirror_interval: Option<MirrorInterval>,

    /// Delete the branches and tags of a mirror that are gone where it fetches from
    #[arg(long, conflicts_with = "no_mirror_prune")]
    pub mirror_prune: bool,
    /// Keep the branches and tags of a mirror that are gone where it fetches from
    #[arg(long)]
    pub no_mirror_prune: bool,

    #[command(flatten)]
    pub yes: YesArg,
}

/// The flags an external tracker has no use for.
const INTERNAL: [&str; 8] = [
    "enable_issues",
    "disable_issues",
    "enable_time_tracking",
    "disable_time_tracking",
    "restrict_time_tracking",
    "no_restrict_time_tracking",
    "enable_dependencies",
    "disable_dependencies",
];

/// `Some` only when one of a pair of flags was given.
pub(super) fn toggle(on: bool, off: bool) -> Option<bool> {
    (on || off).then_some(on)
}

/// The first of `flags` that was given.
fn given(flags: &[(bool, &'static str)]) -> Option<&'static str> {
    flags.iter().find(|(given, _)| *given).map(|(_, flag)| *flag)
}

impl Settings {
    /// Put what the flags say into `body`: of a tracker, only the parts they name.
    pub(super) fn put(&self, body: &mut EditRepoOption) {
        body.has_packages = toggle(self.enable_packages, self.disable_packages);
        body.default_update_style = self.default_update_style.map(|s| s.as_query().to_owned());
        body.allow_rebase_update = toggle(self.allow_rebase_update, self.disallow_rebase_update);
        body.default_allow_maintainer_edit =
            toggle(self.default_allow_maintainer_edit, self.no_default_allow_maintainer_edit);
        body.ignore_whitespace_conflicts =
            toggle(self.ignore_whitespace_conflicts, self.no_ignore_whitespace_conflicts);
        body.globally_editable_wiki =
            toggle(self.globally_editable_wiki, self.no_globally_editable_wiki);
        body.wiki_branch = self.wiki_branch.clone();
        body.mirror_interval = self.mirror_interval.map(MirrorInterval::as_go);
        body.enable_prune = toggle(self.mirror_prune, self.no_mirror_prune);
        body.external_wiki =
            self.external_wiki.clone().map(|url| ExternalWiki { external_wiki_url: Some(url) });
        let internal = InternalTracker {
            enable_time_tracker: toggle(self.enable_time_tracking, self.disable_time_tracking),
            allow_only_contributors_to_track_time: toggle(
                self.restrict_time_tracking,
                self.no_restrict_time_tracking,
            ),
            enable_issue_dependencies: toggle(self.enable_dependencies, self.disable_dependencies),
        };
        body.internal_tracker = (internal != InternalTracker::default()).then_some(internal);
        // A pattern is read only with the style that has one.
        let style = self
            .external_tracker_style
            .or(self.external_tracker_pattern.as_ref().map(|_| TrackerStyle::Regexp));
        let external = ExternalTracker {
            external_tracker_url: self.external_tracker.clone(),
            external_tracker_format: self.external_tracker_format.clone(),
            external_tracker_style: style.map(|s| s.as_str().to_owned()),
            external_tracker_regexp_pattern: self.external_tracker_pattern.clone(),
        };
        body.external_tracker = (external != ExternalTracker::default()).then_some(external);
    }

    /// The flags given that Forgejo stores in the pull-request unit.
    pub(super) fn of_pull_requests(&self) -> [(bool, &'static str); 7] {
        [
            (self.default_update_style.is_some(), "--default-update-style"),
            (self.allow_rebase_update, "--allow-rebase-update"),
            (self.disallow_rebase_update, "--disallow-rebase-update"),
            (self.default_allow_maintainer_edit, "--default-allow-maintainer-edit"),
            (self.no_default_allow_maintainer_edit, "--no-default-allow-maintainer-edit"),
            (self.ignore_whitespace_conflicts, "--ignore-whitespace-conflicts"),
            (self.no_ignore_whitespace_conflicts, "--no-ignore-whitespace-conflicts"),
        ]
    }

    /// The first flag given that only the built-in tracker has a place for.
    fn of_internal_tracker(&self) -> Option<&'static str> {
        given(&[
            (self.enable_time_tracking, "--enable-time-tracking"),
            (self.disable_time_tracking, "--disable-time-tracking"),
            (self.restrict_time_tracking, "--restrict-time-tracking"),
            (self.no_restrict_time_tracking, "--no-restrict-time-tracking"),
            (self.enable_dependencies, "--enable-dependencies"),
            (self.disable_dependencies, "--disable-dependencies"),
        ])
    }

    fn of_mirror(&self) -> Option<&'static str> {
        given(&[
            (self.mirror_interval.is_some(), "--mirror-interval"),
            (self.mirror_prune, "--mirror-prune"),
            (self.no_mirror_prune, "--no-mirror-prune"),
        ])
    }
}

/// Whether the settings in `body` can only be sent once the repository was read: those here, and
/// the tracker or the wiki switched on or off, which is where an external one is lost.
pub(super) fn needs_the_repository(body: &EditRepoOption) -> bool {
    body.has_issues.is_some()
        || body.has_wiki.is_some()
        || body.internal_tracker.is_some()
        || body.external_tracker.is_some()
        || body.external_wiki.is_some()
        || body.globally_editable_wiki.is_some()
        || body.wiki_branch.is_some()
        || body.mirror_interval.is_some()
        || body.enable_prune.is_some()
}

/// `sending` completed from the repository as it is `now`, or refused where Forgejo would drop a
/// part of it.
pub(super) fn settle(
    slug: &RepoSlug,
    now: &Repository,
    flags: &Settings,
    sending: &mut EditRepoOption,
) -> Result<()> {
    if let Some(flag) = flags.of_mirror()
        && !now.mirror
    {
        return Err(usage(format!(
            "{slug} is not a mirror that Forgejo fetches from elsewhere, so there is nothing for \
             {flag} to change"
        )));
    }
    settle_update_style(slug, now, sending)?;
    settle_tracker(slug, now, flags, sending)?;
    settle_wiki(slug, now, sending)
}

/// The default way to bring a pull request up to date stays one that is allowed.
fn settle_update_style(slug: &RepoSlug, now: &Repository, sending: &EditRepoOption) -> Result<()> {
    if sending.default_update_style.is_none() && sending.allow_rebase_update != Some(false) {
        return Ok(());
    }
    // A unit switched on afresh allows a rebase and merges by default.
    let (style, allowed) = match now.has_pull_requests {
        true => (now.default_update_style.as_str(), now.allow_rebase_update),
        false => ("merge", true),
    };
    let rebases = sending.default_update_style.as_deref().unwrap_or(style) == "rebase";
    if !rebases || sending.allow_rebase_update.unwrap_or(allowed) {
        return Ok(());
    }
    Err(usage(match sending.default_update_style {
        Some(_) => format!(
            "--default-update-style rebase is a style {slug} would not allow; add \
             --allow-rebase-update"
        ),
        None => format!(
            "rebase is how {slug} brings a pull request up to date by default; also pass \
             --default-update-style merge"
        ),
    }))
}

fn settle_tracker(
    slug: &RepoSlug,
    now: &Repository,
    flags: &Settings,
    sending: &mut EditRepoOption,
) -> Result<()> {
    if let Some(asked) = &mut sending.external_tracker {
        let held = now.external_tracker.clone().unwrap_or_default();
        let moved = asked.external_tracker_url.is_some()
            && asked.external_tracker_url != held.external_tracker_url;
        let format = held.external_tracker_format.as_deref().unwrap_or_default();
        if moved && asked.external_tracker_format.is_none() && !format.is_empty() {
            return Err(usage(format!(
                "{slug} links an issue by its number to {}, which --external-tracker does not \
                 change; also pass --external-tracker-format, with '' for no such links",
                redact::argument(format)
            )));
        }
        keep(&mut asked.external_tracker_url, held.external_tracker_url);
        keep(&mut asked.external_tracker_format, held.external_tracker_format);
        keep(&mut asked.external_tracker_style, held.external_tracker_style);
        keep(&mut asked.external_tracker_regexp_pattern, held.external_tracker_regexp_pattern);
        let blank = |value: &Option<String>| value.as_deref().unwrap_or_default().is_empty();
        if blank(&asked.external_tracker_url) {
            return Err(usage(format!(
                "{slug} has no external tracker; name its address with --external-tracker"
            )));
        }
        let by_pattern = asked.external_tracker_style.as_deref() == Some("regexp");
        if by_pattern && blank(&asked.external_tracker_regexp_pattern) {
            return Err(usage(
                "the tracker style regexp needs the pattern: --external-tracker-pattern",
            ));
        }
        if !by_pattern && flags.external_tracker_pattern.is_some() {
            return Err(usage(
                "--external-tracker-pattern is read only with --external-tracker-style regexp",
            ));
        }
        sending.has_issues = Some(true);
        return Ok(());
    }
    if let (Some(flag), None) = (flags.of_internal_tracker(), sending.has_issues) {
        let what = match (now.has_issues, &now.external_tracker) {
            (_, Some(_)) => "keeps its issues in an external tracker",
            (false, None) => "has its issues switched off",
            (true, None) => "",
        };
        if !what.is_empty() {
            return Err(usage(format!(
                "{slug} {what}, so Forgejo would not keep {flag}; add --enable-issues to turn the \
                 built-in tracker on"
            )));
        }
    }
    if let Some(asked) = &mut sending.internal_tracker {
        // What Forgejo gives a tracker switched on afresh. It reads a part left out as false.
        let held = now.internal_tracker.clone().unwrap_or_default();
        keep(&mut asked.enable_time_tracker, held.enable_time_tracker.or(Some(true)));
        keep(
            &mut asked.allow_only_contributors_to_track_time,
            held.allow_only_contributors_to_track_time.or(Some(true)),
        );
        keep(&mut asked.enable_issue_dependencies, held.enable_issue_dependencies.or(Some(true)));
    }
    if let (Some(on), Some(held)) = (sending.has_issues, &now.external_tracker) {
        let parts = [
            ("format", &held.external_tracker_format),
            ("style", &held.external_tracker_style),
            ("pattern", &held.external_tracker_regexp_pattern),
        ];
        let rest: Vec<String> = parts
            .into_iter()
            .filter_map(|(what, value)| Some((what, value.as_deref().filter(|v| !v.is_empty())?)))
            .map(|(what, value)| format!("{what} {}", redact::argument(value)))
            .collect();
        dropped(on, "tracker", held.external_tracker_url.as_deref().unwrap_or_default(), &rest);
    }
    Ok(())
}

fn settle_wiki(slug: &RepoSlug, now: &Repository, sending: &mut EditRepoOption) -> Result<()> {
    if sending.external_wiki.is_some() {
        sending.has_wiki = Some(true);
        return Ok(());
    }
    let held = now.external_wiki.as_ref().map(|w| w.external_wiki_url.as_deref().unwrap_or(""));
    if let (Some(on), Some(url)) = (sending.has_wiki, held) {
        dropped(on, "wiki", url, &[]);
    } else if sending.has_wiki != Some(true)
        && sending.globally_editable_wiki.is_some()
        && (held.is_some() || !now.has_wiki)
    {
        let what = if held.is_some() { "is kept elsewhere" } else { "is switched off" };
        return Err(usage(format!(
            "the wiki of {slug} {what}, so Forgejo would not keep who may edit it; add \
             --enable-wiki to turn the built-in one on"
        )));
    }
    Ok(())
}

fn keep<T>(asked: &mut Option<T>, held: Option<T>) {
    if asked.is_none() {
        *asked = held;
    }
}

/// Say which external tracker or wiki goes, with the `rest` of what it was set to: Forgejo forgets it
/// when the unit is switched on, and when it is switched off too, and it is kept nowhere else.
fn dropped(on: bool, what: &str, url: &str, rest: &[String]) {
    let url = redact::url(url);
    let rest = if rest.is_empty() { String::new() } else { format!(" ({})", rest.join(", ")) };
    support::warn(&match on {
        true => {
            format!("note: the built-in {what} takes the place of the external one at {url}{rest}")
        }
        false => format!("note: Forgejo forgets the external {what} at {url}{rest}"),
    });
}

/// Check a rename of the wiki's branch to `to`, and ask first where it moves the HEAD of the
/// repository itself, which is what comes back.
///
/// Forgejo points that HEAD at the new name once it has renamed the branch (`NormalizeWikiBranch`):
/// not for a wiki with no pages, and to no effect when the default branch has that name. It does so
/// in an empty repository too, and a first push of the instance's default branch leaves it there. Not
/// where the wiki has a branch of the new name, but no route says which ones it has.
pub(super) async fn rename_wiki_branch(
    api: &Api,
    slug: &RepoSlug,
    now: &Repository,
    to: &str,
    args: &super::edit::Args,
) -> Result<bool> {
    if now.archived {
        return Err(usage(format!(
            "{slug} is archived, and Forgejo renames no wiki branch there; unarchive it first"
        )));
    }
    // Forgejo makes another branch the default before it gets to the wiki's.
    let stays = args.default_branch.as_deref().is_none_or(|default| default == now.default_branch);
    if now.wiki_branch == to || (stays && now.default_branch == to) {
        return Ok(false);
    }
    if !has_pages(api, slug, now).await? {
        return Ok(false);
    }
    let question = format!(
        "Rename the wiki's branch to {to}? Forgejo then points the HEAD of {slug} itself at {to} \
         too, so a new clone checks out that branch, or nothing where there is none, until the \
         default branch is changed. (A wiki that has a branch {to} already shows that one instead, \
         and nothing else changes.)"
    );
    support::confirm(args.settings.yes, support::Action::Question(&question))?;
    Ok(true)
}

/// How to undo what [`rename_wiki_branch`] asks about. The default branch sent as it is changes
/// nothing, and neither does any sent for an empty repository.
pub(super) fn how_to_restore_head(slug: &RepoSlug, now: &Repository) -> String {
    let default_branch = now.default_branch.as_str();
    let first = if now.empty { "once something is pushed to it, " } else { "" };
    let back = support::command("repo edit")
        .operand(&slug.to_string())
        .flag_value("--default-branch", default_branch);
    format!(
        "note: the HEAD of {slug} may no longer be {default_branch}. If a new clone does not check \
         that out, {first}make another branch the default, and then run `{back}`"
    )
}

/// `e`, Forgejo's refusal of `sent`, with what may be changed all the same: it applies an edit in
/// parts, in this order, and does not take the ones before the refused one back.
pub(super) fn halfway(e: Error, sent: &EditRepoOption) -> Error {
    let mut parts = Vec::new();
    let basic = EditRepoOption {
        name: sent.name.clone(),
        description: sent.description.clone(),
        website: sent.website.clone(),
        private: sent.private,
        template: sent.template,
        default_branch: sent.default_branch.clone(),
        wiki_branch: sent.wiki_branch.clone(),
        ..EditRepoOption::default()
    };
    let but_the_units = EditRepoOption {
        mirror_interval: sent.mirror_interval.clone(),
        enable_prune: sent.enable_prune,
        ..basic.clone()
    };
    if basic != EditRepoOption::default() {
        parts.push("the basic settings");
    }
    if but_the_units != *sent {
        parts.push("the units");
    }
    if sent.mirror_interval.is_some() || sent.enable_prune.is_some() {
        parts.push("the mirror");
    }
    if parts.len() < 2
        || !matches!(e.kind(), ErrorKind::Validation { .. } | ErrorKind::ServerError { .. })
    {
        return e;
    }
    e.with_hint(format!(
        "Forgejo applies {} one after the other, so those before the refused one may be changed \
         already.",
        parts.join(", then ")
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;
    use serde_json::{Value, json};

    use crate::cmd::support::testing as t;

    const REPO: &str = "/api/v1/repos/o/r";

    fn repo(more: Value) -> String {
        let mut repo = json!({
            "full_name": "o/r", "default_branch": "main", "wiki_branch": "main",
            "has_issues": true, "has_wiki": true, "has_pull_requests": true,
            "allow_rebase_update": true, "default_update_style": "merge",
        });
        repo.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        repo.to_string()
    }

    /// `fjo repo edit o/r <argv>` on the repository `before`, which Forgejo answers with `after`:
    /// what was said, and the body it was sent.
    fn edit(argv: &[&str], before: Value, after: Value) -> (t::Said, Option<Value>) {
        answered(argv, before, Canned::json(200, repo(after)))
    }

    fn answered(argv: &[&str], before: Value, answer: Canned) -> (t::Said, Option<Value>) {
        let fake = t::on(t::transport(), "GET", REPO, Canned::json(200, repo(before)));
        let fake = Arc::new(t::on(fake, "PATCH", REPO, answer));
        let said = t::run_both(&[&["repo", "edit", "o/r"], argv].concat(), &fake, t::checkout);
        let sent =
            (!t::calls(&fake, "PATCH", REPO).is_empty()).then(|| t::body(&fake, "PATCH", REPO));
        (said, sent)
    }

    fn refused(argv: &[&str], before: Value) -> String {
        let (said, sent) = edit(argv, before, json!({}));
        let e = said.result.expect_err("refused");
        assert_eq!((e.exit_code(), sent), (2, None), "{argv:?}: {e}");
        e.to_string()
    }

    /// Bug this prevents: the address of a tracker blanked by a change of its style. Forgejo
    /// replaces what it holds of an external tracker as a whole.
    #[test]
    fn an_external_tracker_keeps_what_was_not_named() {
        let held = json!({
            "external_tracker_url": "https://bugs.test", "external_tracker_style": "numeric",
            "external_tracker_format": "https://bugs.test/{index}",
            "external_tracker_regexp_pattern": "",
        });
        let mut now = held.clone();
        now["external_tracker_style"] = json!("alphanumeric");
        let (said, sent) = edit(
            &["--external-tracker-style", "alphanumeric"],
            json!({"external_tracker": held}),
            json!({"external_tracker": now}),
        );
        said.result.unwrap();
        assert_eq!(sent, Some(json!({"has_issues": true, "external_tracker": now})));
    }

    /// Forgejo looks at an external tracker or wiki only with the unit on, so that is sent too.
    #[test]
    fn an_external_tracker_and_wiki_switch_their_unit_on() {
        let tracker = json!({
            "external_tracker_url": "https://bugs.test", "external_tracker_style": "regexp",
            "external_tracker_regexp_pattern": "BUG-([0-9]+)",
        });
        let wiki = json!({"external_wiki_url": "https://wiki.test"});
        let argv = [
            "--external-tracker=https://bugs.test",
            "--external-tracker-pattern=BUG-([0-9]+)",
            "--external-wiki=https://wiki.test",
        ];
        let after = json!({"external_tracker": tracker, "external_wiki": wiki});
        let (said, sent) = edit(&argv, json!({"has_issues": false, "has_wiki": false}), after);
        said.result.unwrap();
        let want = json!({
            "has_issues": true, "has_wiki": true, "external_tracker": tracker,
            "external_wiki": wiki,
        });
        assert_eq!(sent, Some(want));
    }

    /// Bug this prevents: issue dependencies switched off by a change of who tracks time. Forgejo
    /// reads what the built-in tracker's settings leave out as false.
    #[test]
    fn the_built_in_tracker_keeps_what_was_not_named() {
        let tracker = |time, only, needs| {
            json!({
                "enable_time_tracker": time, "allow_only_contributors_to_track_time": only,
                "enable_issue_dependencies": needs,
            })
        };
        let (said, sent) = edit(
            &["--no-restrict-time-tracking"],
            json!({"internal_tracker": tracker(false, true, true)}),
            json!({"internal_tracker": tracker(false, false, true)}),
        );
        said.result.unwrap();
        assert_eq!(sent, Some(json!({"internal_tracker": tracker(false, false, true)})));
        // Switched on afresh it has Forgejo's defaults.
        let (said, sent) = edit(
            &["--enable-issues", "--disable-dependencies"],
            json!({"has_issues": false}),
            json!({"internal_tracker": tracker(true, true, false)}),
        );
        said.result.unwrap();
        let want = json!({"has_issues": true, "internal_tracker": tracker(true, true, false)});
        assert_eq!(sent, Some(want));
    }

    /// Bug this prevents: exit 0 for a setting that Forgejo drops because what holds it is off,
    /// of another kind, or not there.
    #[test]
    fn a_setting_with_nothing_to_hold_it_is_refused() {
        let outside = json!({
            "external_tracker": {"external_tracker_url": "https://bugs.test"},
            "external_wiki": {"external_wiki_url": "https://wiki.test"},
        });
        let off = json!({"has_issues": false, "has_wiki": false, "has_pull_requests": false});
        for (argv, before, says) in [
            (&["--enable-time-tracking"][..], outside.clone(), "add --enable-issues"),
            (&["--disable-dependencies"], off.clone(), "add --enable-issues"),
            (&["--globally-editable-wiki"], outside, "add --enable-wiki"),
            (&["--no-globally-editable-wiki"], off.clone(), "add --enable-wiki"),
            (&["--ignore-whitespace-conflicts"], off, "add --enable-pull-requests"),
            (&["--external-tracker-style", "numeric"], json!({}), "with --external-tracker"),
            (
                &["--external-tracker=https://b.test", "--external-tracker-style=regexp"],
                json!({}),
                "--external-tracker-pattern",
            ),
            (
                &[
                    "--external-tracker=https://b.test",
                    "--external-tracker-style=numeric",
                    "--external-tracker-pattern=x",
                ],
                json!({}),
                "only with --external-tracker-style regexp",
            ),
            (&["--mirror-interval", "8h"], json!({}), "is not a mirror"),
            (&["--no-mirror-prune"], json!({}), "is not a mirror"),
            (
                &["--default-update-style", "rebase"],
                json!({"allow_rebase_update": false}),
                "add --allow-rebase-update",
            ),
            (
                &["--disallow-rebase-update"],
                json!({"default_update_style": "rebase"}),
                "--default-update-style merge",
            ),
            (&["--wiki-branch", "pages"], json!({"archived": true}), "is archived"),
        ] {
            let said = refused(argv, before);
            assert!(said.contains(says), "{argv:?}: {said}");
        }
    }

    /// Bug this prevents: the address of an external tracker gone for good without a word. Forgejo
    /// forgets it when the tracker is switched off too.
    #[test]
    fn a_unit_switched_on_or_off_says_which_external_one_goes() {
        for (argv, on) in [
            (["--enable-issues", "--enable-wiki"], true),
            (["--disable-issues", "--disable-wiki"], false),
        ] {
            let before = json!({
                "external_tracker": {
                    "external_tracker_url": "https://me:s3cret@bugs.test/x",
                    "external_tracker_format": "https://me:s3cret@bugs.test/x/{index}",
                    "external_tracker_style": "regexp",
                    "external_tracker_regexp_pattern": "BUG-([0-9]+)",
                },
                "external_wiki": {"external_wiki_url": "https://wiki.test"},
            });
            let after = json!({"has_issues": on, "has_wiki": on});
            let (said, sent) = edit(&argv, before, after.clone());
            said.result.unwrap();
            assert_eq!(sent, Some(after));
            for part in [
                "bugs.test/x (format https://",
                "bugs.test/x/{index}, style regexp, pattern BUG-([0-9]+))",
                "https://wiki.test\n",
            ] {
                assert!(said.err.contains(part), "{part}: {}", said.err);
            }
            assert!(!said.err.contains("s3cret"), "{}", said.err);
        }
    }

    /// Bug this prevents: a new tracker whose issues are still linked to the old one.
    #[test]
    fn a_tracker_that_moves_does_not_keep_the_old_links() {
        let held = || {
            json!({"external_tracker": {
                "external_tracker_url": "https://old.test", "external_tracker_style": "numeric",
                "external_tracker_format": "https://old.test/{index}",
            }})
        };
        let said = refused(&["--external-tracker", "https://new.test"], held());
        assert!(said.contains("to https://old.test/{index}"), "{said}");
        assert!(said.contains("--external-tracker-format"), "{said}");
        let format = "--external-tracker-format=https://new.test/{index}";
        for argv in [
            &["--external-tracker=https://new.test", format][..],
            &["--external-tracker=https://new.test", "--external-tracker-format="],
            &["--external-tracker=https://old.test"],
        ] {
            assert!(edit(argv, held(), held()).1.is_some(), "{argv:?}");
        }
        // The built-in one and another at once is not a thing to ask for.
        for argv in [
            ["--external-tracker=https://x.test", "--enable-issues"],
            ["--external-wiki=https://x.test", "--enable-wiki"],
        ] {
            let argv = [&["repo", "edit", "o/r"][..], &argv].concat();
            let parsed =
                <crate::cli::Cli as clap::Parser>::try_parse_from([&["fjo"], &argv[..]].concat());
            let Err(e) = parsed else { panic!("{argv:?} is taken") };
            assert_eq!(e.kind(), clap::error::ErrorKind::ArgumentConflict, "{argv:?}: {e}");
        }
    }

    /// Bug this prevents: a repository whose clones check out nothing, because Forgejo points its
    /// HEAD at the new name of the wiki's branch.
    #[test]
    fn a_rename_of_the_wiki_branch_asks_first_when_it_moves_the_head() {
        let argv = ["--wiki-branch", "pages"];
        let said = refused(&argv, json!({"has_wiki_contents": true}));
        assert!(said.contains("HEAD of o/r") && said.contains("--yes"), "{said}");

        let yes = ["--wiki-branch", "pages", "--yes"];
        let after = || json!({"wiki_branch": "pages"});
        let (said, sent) = edit(&yes, json!({"has_wiki_contents": true}), after());
        said.result.unwrap();
        assert_eq!(sent, Some(json!({"wiki_branch": "pages"})));
        assert!(said.err.contains("--default-branch main"), "{}", said.err);

        // Another branch is made the default first, and then the HEAD is pointed at the wiki's.
        let both = ["--wiki-branch", "main", "--default-branch", "other"];
        let said = refused(&both, json!({"has_wiki_contents": true, "wiki_branch": "pages"}));
        assert!(said.contains("HEAD of o/r"), "{said}");

        // Nor does a first push of the instance's default branch put it right.
        let empty = || json!({"has_wiki_contents": true, "empty": true});
        assert!(refused(&argv, empty()).contains("HEAD of o/r"));
        let (said, _) = edit(&yes, empty(), json!({"wiki_branch": "pages", "empty": true}));
        assert!(said.err.contains("once something is pushed to it, make another"), "{}", said.err);

        // Nothing moves where the default branch has that name.
        let before = json!({"has_wiki_contents": true, "default_branch": "pages"});
        let (said, sent) = edit(&argv, before, after());
        said.result.unwrap();
        assert_eq!((sent, said.err.as_str()), (Some(json!({"wiki_branch": "pages"})), ""));
    }

    /// Bug this prevents: a password in the address of a tracker printed by --debug.
    #[test]
    fn a_password_in_an_address_is_never_shown() {
        for more in ["--debug", "--dry-run"] {
            let argv = ["--external-tracker", "https://me:s3cret@bugs.test", more];
            let (said, _) = edit(&argv, json!({}), json!({}));
            let error = said.result.map_or_else(
                |e| forgejo_core::error::render::render(&e, Default::default()),
                |()| String::new(),
            );
            let all = format!("{}{}{error}", said.out, said.err);
            assert!(!all.contains("s3cret"), "{more}: {all}");
            assert!(more == "--dry-run" || all.contains("sets external_tracker"), "{all}");
        }
    }

    /// The interval comes back as Go writes it, which is not how it is sent.
    #[test]
    fn a_mirror_takes_an_interval_and_whether_to_prune() {
        let (said, sent) = edit(
            &["--mirror-interval", "600s", "--mirror-prune"],
            json!({"mirror": true}),
            json!({"mirror": true, "mirror_interval": "10m0s"}),
        );
        said.result.unwrap();
        assert_eq!(sent, Some(json!({"mirror_interval": "0h10m0s", "enable_prune": true})));
    }

    /// Forgejo applies the parts of an edit in turn, and does not take the first back.
    #[test]
    fn a_refusal_says_what_may_be_changed_all_the_same() {
        let run = |argv: &[&str]| {
            let no = Canned::json(422, r#"{"message":"External tracker URL not valid"}"#);
            let e = answered(argv, json!({}), no).0.result.unwrap_err();
            forgejo_core::error::render::render(&e, Default::default())
        };
        let said = run(&["--external-tracker", "x", "--description", "d"]);
        assert!(said.contains("the basic settings, then the units"), "{said}");
        assert!(!run(&["--external-tracker", "x"]).contains("one after the other"));
    }
}
