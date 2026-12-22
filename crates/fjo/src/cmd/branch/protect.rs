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
//!
//! Forgejo applies one rule to a branch and never adds two up: a plain name before every glob, then
//! the older glob ([`protection::applied`]). So a new rule for `main` where `**` protects it already
//! would *replace* what `**` asks for, and is made only for `--separate-rule`, starting from the
//! settings of `**`; and a new glob, or an escaped name, does nothing where an older one matches. The
//! first is refused here, the second refused or warned about, and after a write the branch is read
//! again to see which rule it got.

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::context::RepoContext;
use forgejo_core::error::{Error, Result};
use forgejo_model::{BranchProtection, CreateBranchProtectionOption, EditBranchProtectionOption};

use super::protection_hint;
use super::read::{Pushers, required_checks, rule_rows, rules};
use crate::args::{Principal, RefName, Switch, YesArg};
use crate::cmd::protection::{
    self, AllowListEdit, Rule, RuleLookup, RulePattern, glob, readable_glob,
};
use crate::cmd::support::set_edit::{Compare, SetEdit};
use crate::cmd::support::steps::Steps;
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{self, Emit, not_made, resolve, usage};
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

Forgejo applies one rule to a branch: its own before any glob, then the oldest glob. So a BRANCH
that a glob already protects is refused, naming the command that edits that rule.
--separate-rule gives the branch its own instead, starting from the settings of the glob's.

In a GLOB, '*' stops at a '/' and '**' does not.

Adding or removing pushers turns the allow-list on (only those listed may push directly), or,
when it ends up empty, turns direct pushes off.

A rule whose status checks are 'all' needs every check there is to pass. Adding one to it would
require only that one, so it takes --replace-all-checks, or '*' as another check to keep them all.

  fjo branch protect main
  fjo branch protect main --required-approvals 2 --add-status-check ci/build
  fjo branch protect main --add-pusher alice --add-pusher acme/release
  fjo branch protect --pattern 'release/*' --block-on-rejected-reviews
  fjo branch protect release/2 --separate-rule --required-approvals 2
  fjo branch protect main --remove-status-check ci/build")]
pub struct ProtectArgs {
    /// Branches to protect, each with a rule of its own
    #[arg(value_name = "BRANCH", conflicts_with = "pattern")]
    pub branches: Vec<RefName>,

    /// Protect every branch matching this glob, e.g. 'release/*'
    #[arg(long, value_name = "GLOB")]
    pub pattern: Option<RulePattern>,

    /// Give a BRANCH that a glob protects a rule of its own, which replaces the glob's there
    #[arg(long)]
    pub separate_rule: bool,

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

    /// Where the rule requires every check, require only the added ones
    #[arg(long, requires = "add_status_check")]
    pub replace_all_checks: bool,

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
    replace_all: bool,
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
        if a.separate_rule && a.pattern.is_some() {
            return Err(usage(
                "--separate-rule is for a BRANCH; a --pattern is always its own rule",
            ));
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
            replace_all: a.replace_all_checks,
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
            if current.enable_status_check && held.is_empty() {
                self.narrows_all(pattern)?;
            }
            let absent: Vec<&String> =
                self.checks.remove.iter().filter(|c| !held.contains(c)).collect();
            if let Some(first) = absent.first() {
                return Err(usage(format!(
                    "{first} is not a required check of {pattern}, so removing it changes nothing"
                )));
            }
            let contexts = self.checks.apply(held.to_vec(), Compare::Exact);
            if contexts.is_empty() {
                support::warn(&format!(
                    "note: that is the last required check of {pattern}, which then requires none"
                ));
            }
            body.enable_status_check = Some(!contexts.is_empty());
            body.status_check_contexts = Some(contexts);
        }
        Ok(body)
    }

    /// Refuse to turn "every check must pass" into a list of `pattern`'s without being told to.
    fn narrows_all(&self, pattern: &RulePattern) -> Result<()> {
        if !self.checks.remove.is_empty() {
            return Err(usage(format!(
                "{pattern} requires every status check to pass, so there is no list to remove one \
                 from; --add-status-check with --replace-all-checks makes one"
            )));
        }
        // `*` is every check too.
        if self.replace_all || self.checks.add.iter().any(|c| c == "*") {
            return Ok(());
        }
        let added = self.checks.add.join(", ");
        Err(usage(format!(
            "{pattern} requires every status check to pass, and would then require only {added} \
             (all -> {added}); pass --replace-all-checks for that, or add '*' as well to go on \
             requiring every one"
        )))
    }
}

/// What `protect` does for one target, decided (and every refusal made) before any write.
#[derive(Debug)]
enum Action {
    /// No rule yet: create one with this body.
    Create(Box<CreateBranchProtectionOption>),
    /// Create one with this body, which has the settings of the rule with this name.
    Separate(Box<CreateBranchProtectionOption>, String),
    /// Edit the rule with this name.
    Edit(String, Box<EditBranchProtectionOption>),
    /// The rule exists and no flag names a setting: show it.
    Unchanged(Box<BranchProtection>),
}

/// One checked `protect` target: the pattern its rule has, and what to do about it.
#[derive(Debug)]
struct Target {
    pattern: RulePattern,
    /// The branch the rule is for, when there is one: read again once the rule is written.
    branch: Option<String>,
    action: Action,
}

/// What one `protect` works from: the rules there are, and what was asked of them.
struct Work<'a> {
    api: &'a Api,
    ctx: &'a RepoContext,
    rules: Vec<BranchProtection>,
    change: &'a ProtectionChange<'a>,
    pushers: AllowListEdit,
    separate: bool,
}

pub async fn protect(
    rt: &Runtime,
    globals: &GlobalOpts,
    a: &ProtectArgs,
    change: &ProtectionChange<'_>,
    emit: &mut Emit,
) -> Result<()> {
    let ctx = rt.repo(globals)?;
    let api = &support::api(rt);
    let rules = rules(api, &ctx.slug).await?;
    // Every check that can refuse happens here, before the first write.
    protection::check_teams(api, &ctx.slug, &change.principals()).await?;
    let pushers = change.pushers(api).await?;
    let work = Work { api, ctx, rules, change, pushers, separate: a.separate_rule };
    // Two names for one rule (`protect main MAIN`) act once: names are matched ignoring case.
    let same_rule = |t: &Target| {
        let rule = t.pattern.as_str();
        if glob::is_glob(rule) { rule.to_owned() } else { rule.to_lowercase() }
    };
    let plan = match &a.pattern {
        Some(glob) => {
            let globs = std::slice::from_ref(glob);
            Plan::resolve(globs, async |g: &RulePattern| work.glob(g).await, same_rule).await?
        }
        None => {
            Plan::resolve(&a.branches, async |b: &RefName| work.branch(b).await, same_rule).await?
        }
    };
    plan.run(async |t| work.apply(t, emit).await).await
}

impl Work<'_> {
    /// What to do for `--pattern`.
    async fn glob(&self, pattern: &RulePattern) -> Result<Target> {
        // Without a glob character it is the rule of one branch, and as able to weaken it.
        if !glob::is_glob(pattern.as_str()) {
            return self.branch(&pattern.as_str().parse()?).await;
        }
        let slug = &self.ctx.slug;
        let target = match protection::find(&self.rules, RuleLookup::Pattern(pattern), slug)? {
            Some(current) => self.edit(current, None)?,
            None => self.create(pattern.clone(), None)?,
        };
        let first = protection::before(&self.rules, pattern.as_str());
        if !first.is_empty() && !matches!(target.action, Action::Unchanged(_)) {
            support::warn(&format!(
                "warning: Forgejo applies one rule to a branch, and these come before {pattern}, so \
                 it changes nothing for the branches they match as well: {}",
                first.join(", ")
            ));
        }
        Ok(target)
    }

    /// What to do for one BRANCH.
    async fn branch(&self, name: &RefName) -> Result<Target> {
        let slug = &self.ctx.slug;
        let own = RulePattern::exactly(name);
        // A rule is a pattern Forgejo applies to whatever branch has that name, so one can be made
        // before the branch exists; a missing branch is only said, in case it is a typo.
        let found = match self.api.repo().get_branch(&slug.owner, &slug.name, name.as_str()).await {
            Ok(branch) => Some(branch),
            Err(e) if e.answered_not_found() => {
                support::warn(&format!(
                    "note: {slug} has no branch {name} yet; the rule protects it once it is pushed"
                ));
                None
            }
            Err(e) => return Err(e),
        };
        let branch = found.is_some().then(|| name.to_string());
        // The server names the rule it applies; for a branch it has not, that is worked out.
        let said = found.map(|b| b.effective_branch_protection_name).filter(|r| !r.is_empty());
        let applied = match said {
            Some(rule) => self.rules.iter().find(|r| r.rule_name == rule),
            None => protection::applied(&self.rules, name.as_str()),
        };
        let its_own = protection::find(&self.rules, RuleLookup::Pattern(&own), slug)?;
        match (applied, its_own) {
            (Some(applied), Some(own)) if applied.rule_name == own.rule_name => {
                self.edit(own, branch)
            }
            (None, Some(own)) => self.edit(own, branch),
            (None, None) => self.create(own, branch),
            // As when an older glob matches a name that, escaped, is a glob itself.
            (Some(applied), Some(own)) => Err(self.covered(
                name,
                applied,
                format!(
                    "the rule {} there is for it alone never applies: Forgejo goes by one rule, \
                     and {} comes first",
                    own.rule_name, applied.rule_name
                ),
            )),
            // The name of a branch with a glob character in it makes a rule that is a glob too.
            (Some(applied), None) if glob::is_glob(own.as_str()) => Err(self.covered(
                name,
                applied,
                format!("a rule of its own is a glob too, so the older {} wins", applied.rule_name),
            )),
            (Some(applied), None) if self.separate => self.separate(own, branch, applied),
            (Some(applied), None) => Err(self.covered(
                name,
                applied,
                "a rule of its own would replace it there; --separate-rule makes one that starts \
                 from its settings"
                    .to_owned(),
            )),
        }
    }

    /// The refusal of a rule for the branch `name`, which `applied` protects.
    fn covered(&self, name: &RefName, applied: &BranchProtection, why: String) -> Error {
        let rule = &applied.rule_name;
        let edit = self.ctx.command_with("branch protect", &[]).flag_value("--pattern", rule);
        usage(format!("{name} is protected by the rule {rule} already, and {why}")).with_hint(
            format!(
                "`{edit}` with the settings to change edits that rule, for every branch it matches"
            ),
        )
    }

    fn create(&self, pattern: RulePattern, branch: Option<String>) -> Result<Target> {
        if self.change.removes() {
            return Err(usage(format!(
                "{pattern} has no protection rule yet, so there is nothing to remove; drop \
                 --remove-pusher and --remove-status-check"
            )));
        }
        let body = Box::new(self.change.create_body(&self.pushers, &pattern));
        Ok(Target { pattern, branch, action: Action::Create(body) })
    }

    fn edit(&self, current: &BranchProtection, branch: Option<String>) -> Result<Target> {
        // As stored, which for a name may be in another case than the branch.
        let pattern = RulePattern::as_stored(&current.rule_name)?;
        let action = if self.change.is_empty() {
            Action::Unchanged(Box::new(current.clone()))
        } else {
            let body = self.change.edit_body(&self.pushers, current, &pattern)?;
            if current.enable_push && current.enable_push_whitelist {
                self.pushers.warn_hidden(&current.rule_name);
            }
            Action::Edit(current.key(), Box::new(body))
        };
        Ok(Target { pattern, branch, action })
    }

    /// A rule for `own` with the settings of `from` and the change on top.
    fn separate(
        &self,
        own: RulePattern,
        branch: Option<String>,
        from: &BranchProtection,
    ) -> Result<Target> {
        let edit = self.change.edit_body(&self.pushers, from, &own)?;
        let body = Box::new(copied(from, edit, &own));
        Ok(Target { pattern: own, branch, action: Action::Separate(body, from.key()) })
    }

    /// Carry out what was decided for one target.
    async fn apply(&self, t: Target, emit: &mut Emit) -> Result<()> {
        let slug = &self.ctx.slug;
        let ops = self.api.repo();
        let mut steps = Steps::default();
        let rule = match t.action {
            Action::Create(body) => {
                let rule = ops.create_branch_protection(&slug.owner, &slug.name, &body).await?;
                steps.done(format!("the rule {} was created", rule.rule_name));
                self.as_asked(&body, &rule, &steps)?;
                self.applies(&t.branch, &rule, true, &steps).await?;
                emit.done(&format!("Protected {} of {slug} ({})", t.pattern, summary(&rule)));
                rule
            }
            Action::Separate(body, from) => {
                let rule = ops.create_branch_protection(&slug.owner, &slug.name, &body).await?;
                steps.done(format!("the rule {} was created", rule.rule_name));
                self.as_asked(&body, &rule, &steps)?;
                self.applies(&t.branch, &rule, true, &steps).await?;
                emit.done(&format!(
                    "Protected {} of {slug} with a rule of its own, from the settings of {from} \
                     ({})",
                    t.pattern,
                    summary(&rule)
                ));
                warn_not_copied(&body, &rule, &from);
                return emit.detail(support::to_value(&rule)?, rule_rows(&rule));
            }
            Action::Unchanged(current) => {
                support::warn(&format!(
                    "{} of {slug} is already protected; pass the settings to change",
                    t.pattern
                ));
                return emit.detail(support::to_value(&current)?, rule_rows(&current));
            }
            Action::Edit(name, body) => {
                let rule =
                    ops.edit_branch_protection(&slug.owner, &slug.name, &name, &body).await?;
                steps.done(format!("the rule {} was changed", rule.rule_name));
                self.as_asked(&body, &rule, &steps)?;
                self.applies(&t.branch, &rule, false, &steps).await?;
                emit.done(&format!(
                    "Updated the protection of {} of {slug} ({})",
                    t.pattern,
                    summary(&rule)
                ));
                rule
            }
        };
        self.pushers.warn_dropped(
            &rule.push_whitelist_usernames,
            &rule.push_whitelist_teams,
            &rule.rule_name,
            WHO_MAY_BE_LISTED,
        );
        emit.detail(support::to_value(&rule)?, rule_rows(&rule))
    }

    /// Check that `rule`, the server's answer, has the settings it was sent.
    fn as_asked(
        &self,
        body: &impl serde::Serialize,
        rule: &BranchProtection,
        steps: &Steps,
    ) -> Result<()> {
        let otherwise = protection::not_as_asked(body, rule)?;
        if otherwise.is_empty() {
            return Ok(());
        }
        let name = &rule.rule_name;
        let view = self.ctx.command_with("branch protection view", &[name.as_str()]);
        let e = not_made(format!("Forgejo answered with other settings: {}", otherwise.join(", ")))
            .look_with(view);
        Err(steps.failed(format!("give {name} the settings asked for"), e, []))
    }

    /// Check that `rule`, just written, is the one Forgejo applies to `branch`: a rule made
    /// meanwhile, or one this matched otherwise than Forgejo does, may come before it. A `new` one
    /// can be taken back.
    async fn applies(
        &self,
        branch: &Option<String>,
        rule: &BranchProtection,
        new: bool,
        steps: &Steps,
    ) -> Result<()> {
        let Some(branch) = branch else { return Ok(()) };
        let slug = &self.ctx.slug;
        let step = format!("protect {branch} with it");
        let view = self.ctx.command_with("branch view", &[branch.as_str()]);
        let now = match self.api.repo().get_branch(&slug.owner, &slug.name, branch).await {
            Ok(now) => now,
            // Deleted meanwhile, so there is nothing to protect.
            Err(e) if e.answered_not_found() => return Ok(()),
            Err(e) => return Err(steps.failed(step, e, [view.into()])),
        };
        let applied = &now.effective_branch_protection_name;
        let e = match (now.protected, applied.as_str()) {
            (true, name) if name == rule.rule_name => return Ok(()),
            // It names the rule to administrators alone.
            (true, "") => return Ok(()),
            (true, other) => not_made(format!("Forgejo applies the rule {other} to {branch}")),
            (false, _) => not_made(format!("Forgejo says that {branch} is not protected")),
        };
        let undo = self.ctx.command_with("branch unprotect", &[rule.rule_name.as_str()]);
        let e = if new { e.with_hint(format!("`{undo}` removes the new rule again")) } else { e };
        Err(steps.failed(step, e.look_with(view), []))
    }
}

/// Whom Forgejo keeps on a branch rule's allow-lists.
const WHO_MAY_BE_LISTED: &str =
    "a user needs write access to the repository, and a team needs access to it";

/// The body that creates `own` with every setting of `from` the API shows, and `edit` on top.
fn copied(
    from: &BranchProtection,
    edit: EditBranchProtectionOption,
    own: &RulePattern,
) -> CreateBranchProtectionOption {
    let from = from.clone();
    CreateBranchProtectionOption {
        rule_name: Some(own.to_string()),
        required_approvals: edit.required_approvals.or(Some(from.required_approvals)),
        enable_push: edit.enable_push.or(Some(from.enable_push)),
        enable_push_whitelist: edit.enable_push_whitelist.or(Some(from.enable_push_whitelist)),
        push_whitelist_usernames: edit
            .push_whitelist_usernames
            .or(Some(from.push_whitelist_usernames)),
        push_whitelist_teams: edit.push_whitelist_teams.or(Some(from.push_whitelist_teams)),
        push_whitelist_deploy_keys: Some(from.push_whitelist_deploy_keys),
        enable_status_check: edit.enable_status_check.or(Some(from.enable_status_check)),
        status_check_contexts: edit.status_check_contexts.or(Some(from.status_check_contexts)),
        block_on_rejected_reviews: edit
            .block_on_rejected_reviews
            .or(Some(from.block_on_rejected_reviews)),
        dismiss_stale_approvals: edit
            .dismiss_stale_approvals
            .or(Some(from.dismiss_stale_approvals)),
        enable_merge_whitelist: Some(from.enable_merge_whitelist),
        merge_whitelist_usernames: Some(from.merge_whitelist_usernames),
        merge_whitelist_teams: Some(from.merge_whitelist_teams),
        enable_approvals_whitelist: Some(from.enable_approvals_whitelist),
        approvals_whitelist_username: Some(from.approvals_whitelist_username),
        approvals_whitelist_teams: Some(from.approvals_whitelist_teams),
        block_on_official_review_requests: Some(from.block_on_official_review_requests),
        block_on_outdated_branch: Some(from.block_on_outdated_branch),
        ignore_stale_approvals: Some(from.ignore_stale_approvals),
        require_signed_commits: Some(from.require_signed_commits),
        protected_file_patterns: Some(from.protected_file_patterns),
        unprotected_file_patterns: Some(from.unprotected_file_patterns),
        apply_to_admins: Some(from.apply_to_admins),
        ..Default::default()
    }
}

/// Say what of the rule `from` is not in `rule`, made with `sent`: the names Forgejo did not keep,
/// and, where the rule has an allow-list, those it does not show at all.
fn warn_not_copied(sent: &CreateBranchProtectionOption, rule: &BranchProtection, from: &str) {
    let lists = [
        (
            "push",
            rule.enable_push_whitelist,
            &sent.push_whitelist_usernames,
            &rule.push_whitelist_usernames,
            "",
        ),
        (
            "push",
            rule.enable_push_whitelist,
            &sent.push_whitelist_teams,
            &rule.push_whitelist_teams,
            "team ",
        ),
        (
            "merge",
            rule.enable_merge_whitelist,
            &sent.merge_whitelist_usernames,
            &rule.merge_whitelist_usernames,
            "",
        ),
        (
            "merge",
            rule.enable_merge_whitelist,
            &sent.merge_whitelist_teams,
            &rule.merge_whitelist_teams,
            "team ",
        ),
        (
            "approval",
            rule.enable_approvals_whitelist,
            &sent.approvals_whitelist_username,
            &rule.approvals_whitelist_username,
            "",
        ),
        (
            "approval",
            rule.enable_approvals_whitelist,
            &sent.approvals_whitelist_teams,
            &rule.approvals_whitelist_teams,
            "team ",
        ),
    ];
    for (list, _, sent, kept, team) in lists.iter().filter(|(_, on, ..)| *on) {
        for name in sent.iter().flatten() {
            if !kept.iter().any(|k| resolve::same_name_ci(k, name)) {
                support::warn(&format!(
                    "warning: {team}{name} is not on the {list} allow-list of {}; \
                     {WHO_MAY_BE_LISTED}",
                    rule.rule_name
                ));
            }
        }
    }
    if lists.iter().any(|(_, on, ..)| *on) {
        support::warn(&format!(
            "note: Forgejo does not show the names on an allow-list who cannot read the \
             repository, so any that {from} has are not on that of {}",
            rule.rule_name
        ));
    }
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
    if r.enable_status_check {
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
        async |typed: &String| match protection::require_exact(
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
