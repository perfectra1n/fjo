//! `fjo tag protect` and `fjo tag unprotect`.
//!
//! A tag protection rule says who may create (and delete) tags matching a pattern; everybody
//! else is refused, admins included. So a rule with nobody on its allow-list blocks every matching
//! tag: Forgejo refuses to create one, and `protect` also refuses the edit that would empty one,
//! pointing at `unprotect` instead. The allow-list changes through `--add-allowed` and
//! `--remove-allowed` on what the rule holds now.

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::error::Result;
use forgejo_core::types::RepoSlug;
use forgejo_model::{CreateTagProtectionOption, EditTagProtectionOption, TagProtection};

use super::read::{rule_rows, rules};
use crate::args::{Principal, YesArg};
use crate::cmd::protection::{self, AllowListEdit, Rule, RuleLookup, RulePattern};
use crate::cmd::support::set_edit::{Compare, SetEdit};
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{self, Emit, usage};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Protect tags matching a pattern, or change who may create them.

Only the users and ORG/TEAMs on a rule's allow-list may create or delete matching tags, so a
new rule needs at least one --add-allowed: a rule that allows nobody blocks every tag it
matches.

A tag that several rules match may be created by anybody one of them allows, so a second rule
can only let more people in: to let fewer in, use --remove-allowed on each rule that matches.

A PATTERN is a glob, or a regular expression between slashes, such as '/^v[0-9]+/',
in the syntax of Go. One Forgejo could not read is refused, because it would break every tag.

  fjo tag protect 'v*' --add-allowed @me
  fjo tag protect 'v*' --add-allowed acme/release --remove-allowed alice
  fjo tag protect 'release-*' 'v*' --add-allowed bob")]
pub struct ProtectArgs {
    /// Tag names or globs, each with a rule of its own
    #[arg(
        value_name = "PATTERN",
        required = true,
        num_args = 1..,
        value_parser = RulePattern::of_tags
    )]
    pub patterns: Vec<RulePattern>,

    /// Let this user or ORG/TEAM create matching tags. Repeatable
    #[arg(long, value_name = "USER|ORG/TEAM")]
    pub add_allowed: Vec<Principal>,

    /// Stop letting this user or ORG/TEAM create matching tags. Repeatable
    #[arg(long, value_name = "USER|ORG/TEAM")]
    pub remove_allowed: Vec<Principal>,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Remove tag protection rules, named by their pattern. Every rule is found before any is removed.

  fjo tag unprotect 'v*'
  fjo tag unprotect 'v*' 'release-*' --yes")]
pub struct UnprotectArgs {
    /// The rules' patterns
    #[arg(
        value_name = "PATTERN",
        required = true,
        num_args = 1..,
        value_parser = RulePattern::as_stored
    )]
    pub patterns: Vec<RulePattern>,

    #[command(flatten)]
    pub yes: YesArg,
}

/// The allow-list edit `protect` was given, checked before the runtime.
pub fn check(a: &ProtectArgs) -> Result<SetEdit<'_, Principal>> {
    let allowed = SetEdit::new(&a.add_allowed, &a.remove_allowed);
    allowed.validate("allowed", Compare::IgnoreCase)?;
    Ok(allowed)
}

/// One checked `protect` target: the rule to edit, or the pattern of the one to create, and the
/// allow-list it ends up with.
#[derive(Debug)]
struct Target {
    pattern: RulePattern,
    existing: Option<TagProtection>,
    users: Vec<String>,
    teams: Vec<String>,
}

pub async fn protect(
    rt: &Runtime,
    globals: &GlobalOpts,
    a: &ProtectArgs,
    allowed: SetEdit<'_, Principal>,
    emit: &mut Emit,
) -> Result<()> {
    let ctx = rt.repo(globals)?;
    let slug = ctx.slug.clone();
    let api = support::api(rt);
    let all = rules(&api, &slug).await?;
    let principals: Vec<&Principal> = allowed.add.iter().chain(allowed.remove).collect();
    protection::check_teams(&api, &slug, &principals).await?;
    let edit = AllowListEdit::resolve(&api, allowed, "allowed").await?;
    // Every refusal happens here, before the first write.
    let plan = Plan::resolve(
        &a.patterns,
        async |pattern: &RulePattern| {
            let existing = protection::find(&all, RuleLookup::Pattern(pattern), &slug)?.cloned();
            let (users, teams) = match &existing {
                Some(r) => {
                    let absent = edit.absent_removals(&r.whitelist_usernames, &r.whitelist_teams);
                    if !absent.is_empty() {
                        return Err(usage(format!(
                            "{} cannot create tags matching {pattern} now, so removing them \
                             changes nothing",
                            absent.join(", ")
                        )));
                    }
                    edit.apply(&r.whitelist_usernames, &r.whitelist_teams)
                }
                None if edit.removes() => {
                    return Err(usage(format!(
                        "{pattern} has no protection rule yet, so there is nothing to remove; \
                         drop --remove-allowed"
                    )));
                }
                None => edit.apply(&[], &[]),
            };
            if users.is_empty() && teams.is_empty() && !(existing.is_some() && allowed.is_empty()) {
                return Err(usage(match existing {
                    None => format!(
                        "a rule that allows nobody blocks every tag matching {pattern}; add \
                         --add-allowed USER or ORG/TEAM"
                    ),
                    Some(_) => format!(
                        "that would leave nobody allowed, which blocks every tag matching \
                         {pattern}; `{}` removes the rule instead",
                        ctx.command_with("tag unprotect", &[pattern.as_str()])
                    ),
                }));
            }
            if existing.is_some() {
                edit.warn_hidden(pattern.as_str());
            }
            Ok(Target { pattern: pattern.clone(), existing, users, teams })
        },
        // `protect 'v*' 'v*'` acts once.
        |t: &Target| t.pattern.clone(),
    )
    .await?;
    plan.run(async |t| apply_one(&api, &slug, allowed.is_empty(), &edit, t, emit).await).await
}

/// Create the target's rule, or edit its allow-list, or say there was nothing to change.
async fn apply_one(
    api: &Api,
    slug: &RepoSlug,
    unchanged: bool,
    edit: &AllowListEdit,
    t: Target,
    emit: &mut Emit,
) -> Result<()> {
    let ops = api.repo();
    let rule = match t.existing {
        Some(current) if unchanged => {
            support::warn(&format!(
                "{} of {slug} is already protected; pass --add-allowed or --remove-allowed to \
                 change who may create its tags",
                t.pattern
            ));
            return emit.detail(support::to_value(&current)?, rule_rows(&current));
        }
        Some(current) => {
            let body = EditTagProtectionOption {
                name_pattern: None,
                whitelist_usernames: Some(t.users),
                whitelist_teams: Some(t.teams),
            };
            let rule =
                ops.edit_tag_protection(&slug.owner, &slug.name, current.key(), &body).await?;
            emit.done(&format!("Updated the protection of tags {} of {slug}", t.pattern));
            rule
        }
        None => {
            let body = CreateTagProtectionOption {
                name_pattern: Some(t.pattern.to_string()),
                whitelist_usernames: Some(t.users),
                whitelist_teams: Some(t.teams),
            };
            let rule = ops.create_tag_protection(&slug.owner, &slug.name, &body).await?;
            emit.done(&format!("Protected tags {} of {slug}", t.pattern));
            rule
        }
    };
    edit.warn_dropped(
        &rule.whitelist_usernames,
        &rule.whitelist_teams,
        &rule.name_pattern,
        "a user and a team need access to the repository",
    );
    emit.detail(support::to_value(&rule)?, rule_rows(&rule))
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
        &a.patterns,
        async |pattern: &RulePattern| {
            let rule = protection::require_exact(&all, RuleLookup::Pattern(pattern), &slug)?;
            Ok((rule.pattern().to_owned(), rule.key()))
        },
        |(_, id): &(String, i64)| *id,
    )
    .await?;
    plan.confirm(a.yes, |(pattern, _)| {
        format!("remove tag protection rule {pattern} from {slug}")
    })?;
    plan.run(async |(pattern, id)| {
        api.repo().delete_tag_protection(&slug.owner, &slug.name, id).await?;
        emit.done(&format!("Removed tag protection rule {pattern} from {slug}"));
        Ok(())
    })
    .await
}
