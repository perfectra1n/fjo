//! `fjo branch list`, `view`, and `protection list|view`.

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::Api;
use forgejo_client::query::RepoListBranchesQuery;
use forgejo_core::error::{Resource, Result};
use forgejo_core::http::encode;
use forgejo_core::types::sha::abbreviate;
use forgejo_core::types::{CommitSha, RepoSlug};
use forgejo_model::{Branch, BranchProtection};

use crate::args::RefName;
use crate::cmd::protection::{self, RuleLookup};
use crate::cmd::support::render::{Blank, YesNo, ago, dash, yes_no};
use crate::cmd::support::{self, Emit, Window, not_found, resolve};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
List the repository's branches, marking the default and the protected ones.

  fjo branch list
  fjo branch list -S release
  fjo branch list --json name,protected --jq '.[] | select(.protected) | .name'")]
pub struct ListArgs {
    /// Only branches whose name contains this text, in any case
    #[arg(short = 'S', long, value_name = "TEXT", value_parser = crate::args::search_text)]
    pub search: Option<String>,

    /// Open the repository's branches page in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show a branch: its tip, its protection, and whether you may push to it or merge into it.

Without BRANCH, shows the branch you are on, or the default branch outside a checkout.

  fjo branch view
  fjo branch view main --json name,protected,user_can_push
  fjo branch view release/1.2 -w")]
pub struct ViewArgs {
    /// The branch. Defaults to the branch you are on
    #[arg(value_name = "BRANCH")]
    pub branch: Option<RefName>,

    /// Open the branch in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

#[derive(Debug, ClapArgs)]
pub struct ProtectionArgs {
    #[command(subcommand)]
    pub command: ProtectionCmd,
}

#[derive(Debug, Subcommand)]
pub enum ProtectionCmd {
    /// List the repository's branch protection rules
    #[command(long_about = "\
List the repository's branch protection rules.

  fjo branch protection list
  fjo branch protection list --json rule_name,required_approvals")]
    List,
    #[command(about = "Show one branch protection rule")]
    View(ProtectionViewArgs),
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show one branch protection rule, named by the branch it protects or by its pattern.

  fjo branch protection view main
  fjo branch protection view 'release/*' --json status_check_contexts")]
pub struct ProtectionViewArgs {
    /// The branch the rule protects, or the rule's pattern
    #[arg(value_name = "BRANCH|PATTERN", value_parser = crate::args::ref_name)]
    pub rule: String,
}

pub async fn list(rt: &Runtime, globals: &GlobalOpts, a: &ListArgs, emit: &mut Emit) -> Result<()> {
    let slug = &rt.repo(globals)?.slug;
    if a.web {
        support::left_behind("branches page", &[("--search", a.search.is_some())]);
        return support::Interact::of(rt)
            .open(&support::WebUrl::root(rt).repo(slug)?.segment("branches")?);
    }
    let api = support::api(rt);
    let ops = api.repo();
    let query = RepoListBranchesQuery::default();
    let window = Window::new(globals);
    let stream = ops.list_branches(&slug.owner, &slug.name, &query);
    let branches = match &a.search {
        // The route has no filter, so all of them are read.
        Some(text) => {
            let text = text.to_lowercase();
            let mut all = Window::ALL.drain(stream).await?;
            all.retain(|b: &Branch| b.name.to_lowercase().contains(&text));
            window.of_whole(all)
        }
        None => {
            support::fetch(globals, window, stream, |p| {
                ops.list_branches_page(&slug.owner, &slug.name, &query, p)
            })
            .await?
        }
    };
    // Only the human view marks the default branch, so only it pays for asking which that is.
    let default = if emit.machine() || branches.items.is_empty() {
        String::new()
    } else {
        resolve::default_branch(&api, slug).await?
    };
    emit.list(&branches.items, branches.counted("branches"), |table| {
        table.headers(["BRANCH", "COMMIT", "UPDATED", ""]);
        for b in &branches.items {
            let commit = b.commit.as_ref();
            table.row([
                b.name.as_str(),
                commit.map(|c| abbreviate(&c.id, CommitSha::SHORT)).unwrap_or_default(),
                &ago(commit.and_then(|c| c.timestamp.as_ref()), Blank::Empty),
                marks(b, &default),
            ]);
        }
    })
}

/// The last column of the list.
fn marks(b: &Branch, default: &str) -> &'static str {
    match (b.name == default, b.protected) {
        (true, true) => "default, protected",
        (true, false) => "default",
        (false, true) => "protected",
        (false, false) => "",
    }
}

pub async fn view(rt: &Runtime, globals: &GlobalOpts, a: &ViewArgs, emit: &mut Emit) -> Result<()> {
    let ctx = rt.repo(globals)?;
    let slug = &ctx.slug;
    let api = support::api(rt);
    let name = match &a.branch {
        Some(b) => b.to_string(),
        None => resolve::current_or_default_branch(rt.git(), &api, ctx).await?,
    };
    if a.web {
        return support::Interact::of(rt).open(
            // A branch's `/` stays a `/`, as Forgejo writes its own links.
            &support::WebUrl::root(rt)
                .repo(slug)?
                .segment("src")?
                .segment("branch")?
                .path(&encode::path_like(&name)?),
        );
    }
    let branch = api.repo().get_branch(&slug.owner, &slug.name, &name).await.map_err(|e| {
        if e.answered_not_found() { not_found(Resource::Branch, &name, slug) } else { e }
    })?;
    emit.detail(support::to_value(&branch)?, branch_rows(&branch))
}

/// A branch as a detail view: its tip, its protection, and what the caller may do on it.
pub(super) fn branch_rows(b: &Branch) -> Vec<(String, String)> {
    let commit = b.commit.as_ref();
    let message = commit.and_then(|c| c.message.lines().next()).unwrap_or_default();
    let author = commit.and_then(|c| c.author.as_ref()).map(|u| u.name.as_str());
    let protected = match (b.protected, b.effective_branch_protection_name.as_str()) {
        (false, _) => "no".to_owned(),
        // Forgejo names the rule to the repository's administrators alone.
        (true, "") => "yes".to_owned(),
        (true, rule) => format!("by the rule {rule}"),
    };
    [
        ("branch", b.name.clone()),
        ("commit", commit.map(|c| c.id.clone()).unwrap_or_default()),
        ("message", message.to_owned()),
        ("author", author.unwrap_or_default().to_owned()),
        ("updated", ago(commit.and_then(|c| c.timestamp.as_ref()), Blank::Dash)),
        ("protected", protected),
        ("required approvals", b.required_approvals.to_string()),
        ("status checks", required_checks(b.enable_status_check, &b.status_check_contexts)),
        ("you can push", yes_no(b.user_can_push, YesNo::YesNo).to_owned()),
        ("you can merge", yes_no(b.user_can_merge, YesNo::YesNo).to_owned()),
    ]
    .map(|(label, value)| (label.to_owned(), value))
    .into()
}

/// The status checks a rule requires, in words. Forgejo keeps the list of a rule whose checks are
/// switched off, and requires none of it; one that is on and names none requires every check there
/// is to pass.
pub(super) fn required_checks(enabled: bool, contexts: &[String]) -> String {
    match (enabled, contexts) {
        (false, _) => "not required".to_owned(),
        (true, []) => "all".to_owned(),
        (true, some) => some.join(", "),
    }
}

/// Every branch protection rule of the repository; the route returns them all at once.
pub(super) async fn rules(api: &Api, slug: &RepoSlug) -> Result<Vec<BranchProtection>> {
    api.repo().list_branch_protection(&slug.owner, &slug.name).await
}

pub async fn protection_list(rt: &Runtime, globals: &GlobalOpts, emit: &mut Emit) -> Result<()> {
    let slug = &rt.repo(globals)?.slug;
    let all = rules(&support::api(rt), slug).await?;
    let all = Window::new(globals).of_whole(all);
    emit.list(&all.items, all.counted("branch protection rules"), |table| {
        table.headers(["RULE", "APPROVALS", "PUSH", "STATUS CHECKS"]);
        for r in &all.items {
            table.row([
                r.rule_name.clone(),
                r.required_approvals.to_string(),
                Pushers::of(r).to_string(),
                required_checks(r.enable_status_check, &r.status_check_contexts),
            ]);
        }
    })
}

pub async fn protection_view(
    rt: &Runtime,
    globals: &GlobalOpts,
    a: &ProtectionViewArgs,
    emit: &mut Emit,
) -> Result<()> {
    let slug = &rt.repo(globals)?.slug;
    let all = rules(&support::api(rt), slug).await?;
    let rule = protection::require(&all, RuleLookup::LiteralBranch(&a.rule), slug)?;
    emit.detail(support::to_value(rule)?, rule_rows(rule))
}

/// Who may push straight to a protected branch.
///
/// Decided from the rule's switches, never from the words it prints: a user on the allow-list may
/// be called `no`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Pushers {
    /// Pushing is switched off.
    Nobody,
    /// Pushing is on with no allow-list: everyone with write access.
    AnyoneWithWrite,
    /// Only the allow-list, as `alice, team core, deploy keys` (`-` when it is empty).
    Only(String),
}

impl Pushers {
    pub(super) fn of(r: &BranchProtection) -> Self {
        if !r.enable_push {
            return Self::Nobody;
        }
        if !r.enable_push_whitelist {
            return Self::AnyoneWithWrite;
        }
        let names: Vec<String> = r
            .push_whitelist_usernames
            .iter()
            .cloned()
            .chain(r.push_whitelist_teams.iter().map(|t| format!("team {t}")))
            .chain(r.push_whitelist_deploy_keys.then(|| "deploy keys".to_owned()))
            .collect();
        Self::Only(dash(&names.join(", ")))
    }
}

/// In words: `no`, `anyone with write`, or the names.
impl std::fmt::Display for Pushers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Nobody => f.write_str("no"),
            Self::AnyoneWithWrite => f.write_str("anyone with write"),
            Self::Only(names) => f.write_str(names),
        }
    }
}

/// A protection rule as a detail view: what it protects, every setting fjo can change, and the
/// others that decide who gets past it.
pub(super) fn rule_rows(r: &BranchProtection) -> Vec<(String, String)> {
    let on = |setting: bool| yes_no(setting, YesNo::YesNo).to_owned();
    let mut rows = vec![
        ("rule", r.rule_name.clone()),
        ("required approvals", r.required_approvals.to_string()),
        ("direct pushes", Pushers::of(r).to_string()),
        ("status checks", required_checks(r.enable_status_check, &r.status_check_contexts)),
        ("block on rejected reviews", on(r.block_on_rejected_reviews)),
        ("dismiss stale approvals", on(r.dismiss_stale_approvals)),
        ("require signed commits", on(r.require_signed_commits)),
        ("applies to admins", on(r.apply_to_admins)),
    ];
    if !r.protected_file_patterns.is_empty() {
        rows.push(("protected files", r.protected_file_patterns.clone()));
    }
    rows.into_iter().map(|(label, value)| (label.to_owned(), value)).collect()
}
