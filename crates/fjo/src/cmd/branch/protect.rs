//! `fjo branch protect` and `fjo branch unprotect`.
//!
//! # Create or patch, and never lose a setting
//!
//! `protect` makes a rule when the branch or pattern has none and edits the one there is
//! otherwise. An edit sends **only** the fields a flag named: `--required-approvals 2` on a rule
//! that requires `ci/build` leaves `ci/build` required. Lists change through `--add-X` and
//! `--remove-X`, applied to the rule's current list, never by replacing it, because replacing a
//! set silently drops whatever another admin added.
//!
//! A **new** rule requires one approval, where Forgejo's own default is none, and lets nobody push
//! directly, unless the flags say otherwise.
//!
//! # One branch, one rule
//!
//! `fjo branch protect main` makes a rule for exactly `main`. Forgejo reads every rule name as a
//! glob, so a branch name with a glob character in it gets those characters escaped
//! ([`RulePattern::exactly`]); `--pattern 'release/*'` is the way to ask for a glob.

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::context::RepoContext;
use forgejo_core::error::Result;
use forgejo_core::types::RepoSlug;
use forgejo_model::{BranchProtection, CreateBranchProtectionOption, EditBranchProtectionOption};

use super::protection_hint;
use super::read::{Pushers, required_checks, rule_rows, rules};
use crate::args::{Principal, RefName, Switch, YesArg};
use crate::cmd::protection::{self, AllowListEdit, Rule, RuleLookup, RulePattern, readable_glob};
use crate::cmd::support::set_edit::{Compare, SetEdit};
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{self, Emit, usage};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

/// What a new rule requires when `--required-approvals` is not given.
const DEFAULT_APPROVALS: i64 = 1;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Protect branches, or change how they are protected.

Each BRANCH gets a rule of its own, and may not exist yet: the rule protects it once it is
pushed. --pattern protects every branch matching a glob. A rule that exists is edited, and
only the settings named by a flag change. A new rule requires 1 approval and allows no direct
pushes unless the flags say otherwise.

In a GLOB, '*' stops at a '/' and '**' does not.

Adding or removing pushers turns the allow-list on (only those listed may push directly), or,
when it ends up empty, turns direct pushes off.

  fjo branch protect main
  fjo branch protect main --required-approvals 2 --add-status-check ci/build
  fjo branch protect main --add-pusher alice --add-pusher acme/release
  fjo branch protect --pattern 'release/*' --block-on-rejected-reviews
  fjo branch protect main --remove-status-check ci/build")]
pub struct ProtectArgs {
    /// Branches to protect, each with a rule of its own
    #[arg(value_name = "BRANCH", conflicts_with = "pattern")]
    pub branches: Vec<RefName>,

    /// Protect every branch matching this glob, e.g. 'release/*'
    #[arg(long, value_name = "GLOB")]
    pub pattern: Option<RulePattern>,

    /// Approving reviews a pull request needs (a new rule defaults to 1)
    #[arg(long, value_name = "N")]
    pub required_approvals: Option<u32>,

    /// Let this user or ORG/TEAM push directly. Repeatable
    #[arg(long, value_name = "USER|ORG/TEAM")]
    pub add_pusher: Vec<Principal>,

    /// Stop letting this user or ORG/TEAM push directly. Repeatable
    #[arg(long, value_name = "USER|ORG/TEAM")]
    pub remove_pusher: Vec<Principal>,

    /// Require this status check (a context, or a glob of them) to pass. Repeatable
    #[arg(long, value_name = "CONTEXT")]
    pub add_status_check: Vec<String>,

    /// Stop requiring this status check. Repeatable
    #[arg(long, value_name = "CONTEXT")]
    pub remove_status_check: Vec<String>,

    /// Block merging while a review requests changes
    #[arg(long, overrides_with = "no_block_on_rejected_reviews")]
    pub block_on_rejected_reviews: bool,

    /// Allow merging while a review requests changes
    #[arg(long, overrides_with = "block_on_rejected_reviews")]
    pub no_block_on_rejected_reviews: bool,

    /// Dismiss approvals when new commits are pushed
    #[arg(long, overrides_with = "no_dismiss_stale_approvals")]
    pub dismiss_stale_approvals: bool,

    /// Keep approvals when new commits are pushed
    #[arg(long, overrides_with = "dismiss_stale_approvals")]
    pub no_dismiss_stale_approvals: bool,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Remove branch protection rules, named by the branch they protect or by their pattern. Every
rule is found before any is removed.

A branch protected only by a pattern rule is refused, naming that rule: removing it would
unprotect every branch it matches.

  fjo branch unprotect main
  fjo branch unprotect 'release/*' main --yes")]
pub struct UnprotectArgs {
    /// The branch a rule protects, or a rule's pattern
    #[arg(
        value_name = "BRANCH|PATTERN",
        required = true,
        num_args = 1..,
        value_parser = crate::args::ref_name
    )]
    pub rules: Vec<String>,

    #[command(flatten)]
    pub yes: YesArg,
}

/// Everything `protect` was asked to change, checked before the runtime.
#[derive(Debug, Clone, Copy)]
pub struct ProtectionChange<'a> {
    approvals: Option<u32>,
    pushers: SetEdit<'a, Principal>,
    checks: SetEdit<'a, String>,
    block_on_rejected: Switch,
    dismiss_stale: Switch,
}

impl<'a> ProtectionChange<'a> {
    /// The change the flags describe. No BRANCH and no `--pattern`, or the same value added and
    /// removed, is a usage error.
    pub fn check(a: &'a ProtectArgs) -> Result<Self> {
        // Not a clap requirement, so a bare `--json` can list the fields first.
        if a.branches.is_empty() && a.pattern.is_none() {
            return Err(usage("pass the BRANCH to protect, or --pattern GLOB"));
        }
        let pushers = SetEdit::new(&a.add_pusher, &a.remove_pusher);
        pushers.validate("pusher", Compare::IgnoreCase)?;
        let checks = SetEdit::new(&a.add_status_check, &a.remove_status_check);
        checks.validate("status-check", Compare::Exact)?;
        for check in checks.add {
            if check.trim().is_empty() {
                return Err(usage("the status check to require is empty"));
            }
            // Forgejo requires nothing for one it cannot read.
            readable_glob(check)?;
        }
        Ok(Self {
            approvals: a.required_approvals,
            pushers,
            checks,
            block_on_rejected: Switch::from_flags(
                a.block_on_rejected_reviews,
                a.no_block_on_rejected_reviews,
            ),
            dismiss_stale: Switch::from_flags(
                a.dismiss_stale_approvals,
                a.no_dismiss_stale_approvals,
            ),
        })
    }

    /// No flag named a setting.
    pub fn is_empty(&self) -> bool {
        self.approvals.is_none()
            && self.pushers.is_empty()
            && self.checks.is_empty()
            && self.block_on_rejected == Switch::Untouched
            && self.dismiss_stale == Switch::Untouched
    }

    /// Whether the change removes anything, which a rule that does not exist yet cannot have.
    fn removes(&self) -> bool {
        !self.pushers.remove.is_empty() || !self.checks.remove.is_empty()
    }

    /// Every principal the change names, for [`protection::check_teams`].
    fn principals(&self) -> Vec<&'a Principal> {
        self.pushers.add.iter().chain(self.pushers.remove).collect()
    }

    /// The pushers with `@me` resolved.
    pub async fn pushers(&self, api: &Api) -> Result<AllowListEdit> {
        AllowListEdit::resolve(api, self.pushers, "pusher").await
    }

    /// The body that creates a rule for `pattern`, with the defaults the module docs give.
    pub fn create_body(
        &self,
        pushers: &AllowListEdit,
        pattern: &RulePattern,
    ) -> CreateBranchProtectionOption {
        let (users, teams) = pushers.apply(&[], &[]);
        let may_push = !(users.is_empty() && teams.is_empty());
        let checks = !self.checks.add.is_empty();
        CreateBranchProtectionOption {
            rule_name: Some(pattern.to_string()),
            required_approvals: Some(self.approvals.map_or(DEFAULT_APPROVALS, i64::from)),
            enable_push: Some(may_push),
            enable_push_whitelist: Some(may_push),
            push_whitelist_usernames: may_push.then_some(users),
            push_whitelist_teams: may_push.then_some(teams),
            enable_status_check: Some(checks),
            // Through the set edit, so `--add-status-check x --add-status-check x` sends one.
            status_check_contexts: checks.then(|| self.checks.apply(Vec::new(), Compare::Exact)),
            block_on_rejected_reviews: self.block_on_rejected.get(),
            dismiss_stale_approvals: self.dismiss_stale.get(),
            ..Default::default()
        }
    }

    /// The body that edits `current`: only the fields this change names, each list computed
    /// from what the rule enforces now. An allow-list or a check list that is switched off holds
    /// nothing, whatever names the server kept in it. A removal that would change nothing is
    /// refused, and so is removing a pusher from a rule that lets anyone with write access push.
    pub fn edit_body(
        &self,
        pushers: &AllowListEdit,
        current: &BranchProtection,
        pattern: &RulePattern,
    ) -> Result<EditBranchProtectionOption> {
        let mut body = EditBranchProtectionOption {
            required_approvals: self.approvals.map(i64::from),
            block_on_rejected_reviews: self.block_on_rejected.get(),
            dismiss_stale_approvals: self.dismiss_stale.get(),
            ..Default::default()
        };
        if !self.pushers.is_empty() {
            let (held_users, held_teams): (&[String], &[String]) =
                if current.enable_push && current.enable_push_whitelist {
                    (&current.push_whitelist_usernames, &current.push_whitelist_teams)
                } else {
                    (&[], &[])
                };
            if pushers.removes() {
                if current.enable_push && !current.enable_push_whitelist {
                    return Err(usage(format!(
                        "{pattern} lets anyone with write access push directly, so there is no \
                         allow-list to remove from; --add-pusher limits direct pushes to the \
                         users and teams you list"
                    )));
                }
                let absent = pushers.absent_removals(held_users, held_teams);
                if !absent.is_empty() {
                    return Err(usage(format!(
                        "{} cannot push directly to {pattern} now, so removing them changes \
                         nothing",
                        absent.join(", ")
                    )));
                }
            }
            let (users, teams) = pushers.apply(held_users, held_teams);
            // A list with nobody on it still lets a deploy key push, when the rule says so.
            let keys = current.enable_push
                && current.enable_push_whitelist
                && current.push_whitelist_deploy_keys;
            let may_push = keys || !(users.is_empty() && teams.is_empty());
            // Forgejo reads `enable_push_whitelist` only beside `enable_push: true`.
            body.enable_push = Some(may_push);
            body.enable_push_whitelist = Some(may_push);
            body.push_whitelist_usernames = Some(users);
            body.push_whitelist_teams = Some(teams);
        }
        if !self.checks.is_empty() {
            let held: &[String] =
                if current.enable_status_check { &current.status_check_contexts } else { &[] };
            let absent: Vec<&String> =
                self.checks.remove.iter().filter(|c| !held.contains(c)).collect();
            if let Some(first) = absent.first() {
                return Err(usage(format!(
                    "{first} is not a required check of {pattern}, so removing it changes nothing"
                )));
            }
            let contexts = self.checks.apply(held.to_vec(), Compare::Exact);
            body.enable_status_check = Some(!contexts.is_empty());
            body.status_check_contexts = Some(contexts);
        }
        Ok(body)
    }
}

/// What `protect` does for one target, decided (and every refusal made) before any write.
#[derive(Debug)]
enum Action {
    /// No rule yet: create one with this body.
    Create(CreateBranchProtectionOption),
    /// Edit the rule with this name.
    Edit(String, EditBranchProtectionOption),
    /// The rule exists and no flag names a setting: show it.
    Unchanged(Box<BranchProtection>),
}

/// One checked `protect` target: the pattern its rule has, and what to do about it.
#[derive(Debug)]
struct Target {
    pattern: RulePattern,
    action: Action,
}

pub async fn protect(
    rt: &Runtime,
    globals: &GlobalOpts,
    a: &ProtectArgs,
    change: &ProtectionChange<'_>,
    emit: &mut Emit,
) -> Result<()> {
    let ctx = rt.repo(globals)?;
    let slug = ctx.slug.clone();
    let api = support::api(rt);
    let all = rules(&api, &slug).await?;
    // Every check that can refuse happens here, before the first write.
    protection::check_teams(&api, &slug, &change.principals()).await?;
    let pushers = change.pushers(&api).await?;
    let decide = |pattern: RulePattern| -> Result<Target> {
        let action = match protection::find(&all, RuleLookup::Pattern(&pattern), &slug)? {
            None if change.removes() => {
                return Err(usage(format!(
                    "{pattern} has no protection rule yet, so there is nothing to remove; drop \
                     --remove-pusher and --remove-status-check"
                )));
            }
            None => Action::Create(change.create_body(&pushers, &pattern)),
            Some(current) if change.is_empty() => Action::Unchanged(Box::new(current.clone())),
            Some(current) => {
                Action::Edit(current.key(), change.edit_body(&pushers, current, &pattern)?)
            }
        };
        Ok(Target { pattern, action })
    };
    // Two names for one rule (`protect main main`) act once.
    let same_rule = |t: &Target| t.pattern.clone();
    let plan = match &a.pattern {
        Some(glob) => {
            Plan::resolve(
                std::slice::from_ref(glob),
                async |g: &RulePattern| decide(g.clone()),
                same_rule,
            )
            .await?
        }
        None => {
            Plan::resolve(
                &a.branches,
                async |b: &RefName| {
                    // A rule is a pattern Forgejo applies to whatever branch has that name, so one
                    // can be made before the branch exists; a missing branch is only said, in
                    // case it is a typo.
                    match api.repo().get_branch(&slug.owner, &slug.name, b.as_str()).await {
                        Ok(_) => {}
                        Err(e) if e.answered_not_found() => support::warn(&format!(
                            "note: {slug} has no branch {b} yet; the rule protects it once it is \
                             pushed"
                        )),
                        Err(e) => return Err(e),
                    }
                    decide(RulePattern::exactly(b))
                },
                same_rule,
            )
            .await?
        }
    };
    plan.run(async |t| apply_one(&api, &slug, &pushers, t, emit).await).await
}

/// Carry out what [`protect`] decided for one target.
async fn apply_one(
    api: &Api,
    slug: &RepoSlug,
    pushers: &AllowListEdit,
    t: Target,
    emit: &mut Emit,
) -> Result<()> {
    let ops = api.repo();
    let rule = match t.action {
        Action::Create(body) => {
            let rule = ops.create_branch_protection(&slug.owner, &slug.name, &body).await?;
            emit.done(&format!("Protected {} of {slug} ({})", t.pattern, summary(&rule)));
            rule
        }
        Action::Unchanged(current) => {
            support::warn(&format!(
                "{} of {slug} is already protected; pass the settings to change",
                t.pattern
            ));
            return emit.detail(support::to_value(&current)?, rule_rows(&current));
        }
        Action::Edit(name, body) => {
            let rule = ops.edit_branch_protection(&slug.owner, &slug.name, &name, &body).await?;
            emit.done(&format!(
                "Updated the protection of {} of {slug} ({})",
                t.pattern,
                summary(&rule)
            ));
            rule
        }
    };
    pushers.warn_dropped(
        &rule.push_whitelist_usernames,
        &rule.push_whitelist_teams,
        &rule.rule_name,
        "a user needs write access to the repository, and a team needs access to it",
    );
    emit.detail(support::to_value(&rule)?, rule_rows(&rule))
}

/// The rule in a few words: `1 approval required, no direct pushes, checks ci/build`.
fn summary(r: &BranchProtection) -> String {
    let approvals = match r.required_approvals {
        1 => "1 approval required".to_owned(),
        n => format!("{n} approvals required"),
    };
    let push = match Pushers::of(r) {
        Pushers::Nobody => "no direct pushes".to_owned(),
        who @ (Pushers::AnyoneWithWrite | Pushers::Only(_)) => format!("direct pushes: {who}"),
    };
    let mut parts = vec![approvals, push];
    // `required_checks`'s reading: switched-off checks are not required, whatever is kept.
    if r.enable_status_check && !r.status_check_contexts.is_empty() {
        parts.push(format!("checks {}", required_checks(true, &r.status_check_contexts)));
    }
    parts.join(", ")
}

pub async fn unprotect(
    rt: &Runtime,
    globals: &GlobalOpts,
    a: &UnprotectArgs,
    emit: &mut Emit,
) -> Result<()> {
    let ctx = rt.repo(globals)?;
    let slug = ctx.slug.clone();
    let api = support::api(rt);
    let all = rules(&api, &slug).await?;
    let plan = Plan::resolve(
        &a.rules,
        async |typed: &String| match protection::require(
            &all,
            RuleLookup::LiteralBranch(typed),
            &slug,
        ) {
            Ok(rule) => Ok(rule.key()),
            Err(e) => Err(match covered_by(&api, ctx, typed).await {
                Some(hint) => e.with_hint(hint),
                None => e,
            }),
        },
        // `feat{a,b}` and `feat\{a,b\}` both name the rule `feat\{a,b\}`: removed once.
        Clone::clone,
    )
    .await?;
    plan.confirm(a.yes, |rule| format!("remove branch protection rule {rule} from {slug}"))?;
    plan.run(async |rule| {
        api.repo().delete_branch_protection(&slug.owner, &slug.name, &rule).await?;
        emit.done(&format!("Removed branch protection rule {rule} from {slug}"));
        Ok(())
    })
    .await
}

/// When `typed` is a branch of `ctx`'s repository that a rule protects, the hint naming that
/// rule. Any failure to find out (no such branch, not a branch name) is no hint.
async fn covered_by(api: &Api, ctx: &RepoContext, typed: &str) -> Option<String> {
    let branch = api.repo().get_branch(&ctx.slug.owner, &ctx.slug.name, typed).await.ok()?;
    protection_hint(ctx, &branch)
}

#[cfg(test)]
mod summary_tests {
    use super::*;

    /// The summary reads the rule's switches, not the words the allow-list prints.
    #[test]
    fn a_pusher_named_no_is_not_no_pushes() {
        let only_no = BranchProtection {
            enable_push: true,
            enable_push_whitelist: true,
            push_whitelist_usernames: vec!["no".to_owned()],
            ..BranchProtection::default()
        };
        assert!(summary(&only_no).contains("direct pushes: no"), "{}", summary(&only_no));
        let off = BranchProtection { enable_push: false, ..only_no };
        assert!(summary(&off).contains("no direct pushes"), "{}", summary(&off));
    }
}
