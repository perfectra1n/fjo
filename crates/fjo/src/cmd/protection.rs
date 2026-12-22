//! Branch and tag protection rules, named by the pattern they protect.
//!
//! Forgejo keeps a rule as a glob over branch or tag names: `main`, `release/*`, `v*`. Branch rules
//! are addressed by that pattern, tag rules by a database id nobody knows. The user names either
//! by what they would type, and this module turns that into the rule:
//!
//! * [`RulePattern`] is the pattern a rule is created with. A rule for **one** branch escapes
//!   the glob metacharacters in its name ([`RulePattern::exactly`]), because Forgejo reads every
//!   rule name as a glob: a rule `feat{a,b}` protects `feata` and `featb`, not `feat{a,b}`.
//! * [`find`] and [`require`] find an existing rule by the pattern typed, or by the escaped form
//!   of a branch name.
//! * [`check_teams`] refuses, before anything is written, an `ORG/TEAM` that cannot be on an
//!   allow-list of the repository.

pub mod glob;
mod regexp;

use std::fmt;
use std::iter;
use std::str::FromStr;

use forgejo_client::Api;
use forgejo_core::error::{Error, Result};
use forgejo_core::types::RepoSlug;
use forgejo_model::{BranchProtection, TagProtection};
use serde::Serialize;

use self::glob::Matcher;
use crate::args::{Principal, RefName, Refusal, UserArg, resolve_users};
use crate::cmd::support::resolve::{self, Matching, Miss, Noun};
use crate::cmd::support::set_edit::{Compare, SetEdit};
use crate::cmd::support::{to_value, usage};

/// A protection rule's pattern as Forgejo stores it: a glob over branch or tag names, or, for tags
/// alone, a regular expression between slashes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RulePattern(String);

impl RulePattern {
    /// A glob as typed (`--pattern 'release/*'`), kept verbatim. One Forgejo could not read is
    /// refused: it would keep the rule, and take the pattern for the name of one branch.
    pub fn glob(raw: &str) -> std::result::Result<Self, Refusal> {
        crate::args::ref_name(raw)?;
        if raw.trim().is_empty() {
            return Err(Refusal::new("the pattern is empty; pass a name or a glob such as 'v*'"));
        }
        readable_glob(raw)?;
        Ok(Self(raw.to_owned()))
    }

    /// The pattern of a tag rule to create: a glob, or a regular expression between slashes. One
    /// Forgejo could not read is refused: it would keep the rule, and then fail every tag anybody
    /// makes in the repository.
    pub fn of_tags(raw: &str) -> std::result::Result<Self, Refusal> {
        let pattern = Self::as_stored(raw)?;
        let Some(regex) = pattern.0.strip_prefix('/').and_then(|p| p.strip_suffix('/')) else {
            return Self::glob(&pattern.0);
        };
        regexp::readable(regex).map_err(|why| {
            Refusal::new(format!("Forgejo cannot read the regular expression {pattern}: {why}"))
        })?;
        Ok(pattern)
    }

    /// The pattern of a rule there is, readable or not, so that any can be removed. Forgejo trims
    /// the pattern of a tag rule it creates.
    pub fn as_stored(raw: &str) -> std::result::Result<Self, Refusal> {
        let trimmed = raw.trim();
        // `//` and `//v/` are regular expressions, not the URLs they look like.
        let regex = trimmed.strip_prefix('/').is_some_and(|rest| rest.ends_with('/'));
        if !regex {
            crate::args::ref_name(raw)?;
        }
        Ok(Self(trimmed.to_owned()))
    }

    /// The rule for exactly this name: `*?[]{}\` escaped with `\`, so the glob matches the name
    /// and nothing else.
    pub fn exactly(name: &RefName) -> Self {
        Self(escape(name.as_str()))
    }

    /// Whether this is the rule [`RulePattern::exactly`] makes for `name`.
    pub fn is_exactly(pattern: &str, name: &str) -> bool {
        pattern == escape(name)
    }

    /// The pattern as Forgejo stores it.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for RulePattern {
    type Err = Refusal;

    fn from_str(raw: &str) -> std::result::Result<Self, Refusal> {
        Self::glob(raw)
    }
}

impl fmt::Display for RulePattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Refuse a glob Forgejo's matcher cannot read, which it takes without a word and never applies.
///
/// What it cannot read is a `[…]` that is not closed, is empty, or holds more than one range or a
/// range beside other characters: it is `[abc]`, `[!abc]`, `[a-z]` or `[!a-z]`.
pub fn readable_glob(glob: &str) -> std::result::Result<(), Refusal> {
    let refuse =
        |why: &str| Err(Refusal::new(format!("Forgejo cannot read the pattern {glob:?}: {why}")));
    let mut rest = glob.chars();
    while let Some(c) = rest.next() {
        match c {
            '\\' => {
                rest.next();
            }
            '[' => {
                let mut set: Vec<char> = Vec::new();
                loop {
                    match rest.next() {
                        Some(']') => break,
                        Some('\\') => set.extend(iter::once('\\').chain(rest.next())),
                        Some(c) => set.push(c),
                        None => {
                            return refuse("a '[' is never closed; '\\[' is the character itself");
                        }
                    }
                }
                let set = set.strip_prefix(&['!']).unwrap_or(&set);
                match set {
                    [] => return refuse("'[]' matches nothing"),
                    [lo, '-', hi] if lo > hi => return refuse("a range runs backwards"),
                    [_, '-', _] => {}
                    [_, '-', ..] => {
                        return refuse("a '[…]' holds either one range or a list of characters");
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// The settings `asked` for (a create or an edit body) that the rule the server answered with has
/// otherwise, as `required_approvals is 0`. Not the names on an allow-list, which Forgejo leaves out
/// on purpose: see [`AllowListEdit::warn_dropped`].
pub fn not_as_asked(asked: &impl Serialize, rule: &impl Serialize) -> Result<Vec<String>> {
    let (asked, rule) = (to_value(asked)?, to_value(rule)?);
    let no_pushes = asked["enable_push"] == false;
    let settings = asked.as_object().into_iter().flatten();
    Ok(settings
        .filter(|(name, wanted)| {
            let names = name.contains("whitelist_username") || name.contains("whitelist_teams");
            // Without direct pushes Forgejo keeps nothing about who may.
            let moot = no_pushes && name.contains("push_whitelist");
            !(wanted.is_null() || names || moot) && rule[name.as_str()] != **wanted
        })
        .map(|(name, _)| format!("{name} is {}", rule[name.as_str()]))
        .collect())
}

/// `name` with every glob metacharacter escaped.
fn escape(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 2);
    for c in name.chars() {
        if glob::META.contains(&c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// A server-side protection rule, keyed the way its routes address it.
pub trait Rule {
    /// What the edit and delete routes take: the rule name (branch) or the id (tag).
    type Key: Clone + fmt::Display;
    /// The rule in the words a refusal uses.
    const NOUN: Noun;
    /// The route segment under `repos/{owner}/{repo}` its rules live at, for the command an
    /// ambiguity names.
    const ROUTE: &'static str;
    /// Whether a pattern that is a plain name is compared ignoring case.
    const NAMES_IGNORE_CASE: bool;
    /// The pattern the rule protects.
    fn pattern(&self) -> &str;
    /// What the edit and delete routes take.
    fn key(&self) -> Self::Key;
}

impl Rule for BranchProtection {
    type Key = String;
    const NOUN: Noun = Noun {
        one: "branch protection rule",
        many: "branch protection rules",
        called: "for",
        keys: "patterns",
        field: "rule_name",
    };
    const ROUTE: &'static str = "branch_protections";
    const NAMES_IGNORE_CASE: bool = true;

    /// `rule_name`. The deprecated `branch_name` is not read: Forgejo leaves it empty for a glob.
    fn pattern(&self) -> &str {
        &self.rule_name
    }

    fn key(&self) -> String {
        self.pattern().to_owned()
    }
}

impl Rule for TagProtection {
    type Key = i64;
    const NOUN: Noun = Noun {
        one: "tag protection rule",
        many: "tag protection rules",
        called: "for",
        keys: "patterns",
        field: "name_pattern",
    };
    const ROUTE: &'static str = "tag_protections";
    const NAMES_IGNORE_CASE: bool = false;

    fn pattern(&self) -> &str {
        &self.name_pattern
    }

    fn key(&self) -> i64 {
        self.id
    }
}

/// What a typed name is looked up as. The two are different questions, so they are different
/// variants rather than a flag: a glob must never be read as a branch name, or `--pattern
/// 'feat{a,b}'` would find (and edit) the rule for the one branch called `feat{a,b}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleLookup<'a> {
    /// What `branch unprotect` and `branch protection view` take, a branch name or a pattern: the
    /// rule whose pattern is exactly what was typed, else the rule for exactly that branch
    /// ([`RulePattern::exactly`]'s escaped form), so `unprotect 'feat{a,b}'` finds the rule
    /// `feat\{a,b\}` that `protect 'feat{a,b}'` made.
    LiteralBranch(&'a str),
    /// A pattern (`--pattern`, `branch protect BRANCH`'s escaped rule, every tag rule): only the
    /// rule with exactly this pattern.
    Pattern(&'a RulePattern),
}

impl RuleLookup<'_> {
    /// The patterns to try, in order.
    fn tries(self) -> Vec<String> {
        match self {
            Self::Pattern(p) => vec![p.as_str().to_owned()],
            Self::LiteralBranch(typed) => {
                let escaped = escape(typed);
                if escaped == typed { vec![escaped] } else { vec![typed.to_owned(), escaped] }
            }
        }
    }
}

impl fmt::Display for RuleLookup<'_> {
    /// As typed.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LiteralBranch(typed) => f.write_str(typed),
            Self::Pattern(p) => f.write_str(p.as_str()),
        }
    }
}

/// The rule `lookup` means among `slug`'s `rules`, or `None`. Two rules with the same pattern are
/// refused, listing their keys, rather than guessed between.
///
/// `main` also finds the branch rule `Main` when nothing is spelled `main`, since that is the rule
/// Forgejo applies to the branch.
pub fn find<'a, R: Rule>(
    rules: &'a [R],
    lookup: RuleLookup<'_>,
    slug: &RepoSlug,
) -> Result<Option<&'a R>> {
    if let Some(rule) = find_exact(rules, lookup, slug)? {
        return Ok(Some(rule));
    }
    let typed = lookup.to_string();
    Ok(rules.iter().find(|r| {
        R::NAMES_IGNORE_CASE
            && !glob::is_glob(r.pattern())
            && resolve::same_name_ci(r.pattern(), &typed)
    }))
}

/// [`find`], but only the rule spelled as `lookup` is.
fn find_exact<'a, R: Rule>(
    rules: &'a [R],
    lookup: RuleLookup<'_>,
    slug: &RepoSlug,
) -> Result<Option<&'a R>> {
    for name in lookup.tries() {
        match resolve::pick(rules, &name, |r| r.pattern(), Matching::Exact) {
            Ok(rule) => return Ok(Some(rule)),
            Err(Miss::None { .. }) => {}
            Err(miss @ Miss::Ambiguous { .. }) => {
                let route = format!("repos/{slug}/{}", R::ROUTE);
                return Err(miss.into_error(R::NOUN, &name, slug, &route, |r| r.key().to_string()));
            }
        }
    }
    Ok(None)
}

/// The rule Forgejo applies to the branch `name` among `rules`, in the order it lists them: names
/// before globs, then the older one first.
pub fn applied<'a>(rules: &'a [BranchProtection], name: &str) -> Option<&'a BranchProtection> {
    let name = Matcher::name(name);
    rules.iter().find(|r| Matcher::of_branch_rule(&r.rule_name).overlaps(&name))
}

/// The patterns of `rules` that come first wherever they and `pattern` match one branch: those
/// listed before it, or all of them when it is not among them yet.
pub fn before<'a>(rules: &'a [BranchProtection], pattern: &str) -> Vec<&'a str> {
    let own = Matcher::of_branch_rule(pattern);
    rules
        .iter()
        .map(|r| r.rule_name.as_str())
        .take_while(|rule| *rule != pattern)
        .filter(|rule| Matcher::of_branch_rule(rule).overlaps(&own))
        .collect()
}

/// [`find`], with no rule a usage error that names `slug` and lists every pattern it has.
pub fn require<'a, R: Rule>(
    rules: &'a [R],
    lookup: RuleLookup<'_>,
    slug: &RepoSlug,
) -> Result<&'a R> {
    find(rules, lookup, slug)?.ok_or_else(|| no_rule(rules, lookup, slug))
}

/// [`require`] for a removal, which takes the exact name: a repository can have the rules `main`
/// and `Main`, and an `unprotect main` typed twice would otherwise remove both.
pub fn require_exact<'a, R: Rule>(
    rules: &'a [R],
    lookup: RuleLookup<'_>,
    slug: &RepoSlug,
) -> Result<&'a R> {
    find_exact(rules, lookup, slug)?.ok_or_else(|| no_rule(rules, lookup, slug))
}

fn no_rule<R: Rule>(rules: &[R], lookup: RuleLookup<'_>, slug: &RepoSlug) -> Error {
    Miss::<R>::None { known: rules.iter().map(Rule::pattern).collect() }.into_error(
        R::NOUN,
        &lookup.to_string(),
        slug,
        // A miss lists patterns, never a route.
        "",
        |r: &R| r.key().to_string(),
    )
}

/// Refuse, before any write, an `ORG/TEAM` that cannot be on an allow-list of `slug`: one of an
/// organization other than the owner, which has nowhere to go in a list of bare team names, and
/// any team at all when a user owns the repository, which Forgejo drops without a word. A user or
/// a team that does not exist is left to Forgejo, which refuses it before it writes. No request
/// is made when no team is named.
pub async fn check_teams(api: &Api, slug: &RepoSlug, principals: &[&Principal]) -> Result<()> {
    check_teams_for(api, slug, principals, TeamUse::AllowList).await
}

/// What the teams [`check_teams_for`] checks are named for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeamUse {
    /// The allow-list of a branch's or a tag's protection.
    AllowList,
    /// A review of a pull request.
    Review,
}

/// [`check_teams`], for either use a team of the repository's owner is put to.
pub async fn check_teams_for(
    api: &Api,
    slug: &RepoSlug,
    principals: &[&Principal],
    purpose: TeamUse,
) -> Result<()> {
    let teams: Vec<_> = principals
        .iter()
        .filter_map(|p| match p {
            Principal::Team(t) => Some(t),
            Principal::User(_) => None,
        })
        .collect();
    if teams.is_empty() {
        return Ok(());
    }
    if let Some(foreign) = teams.iter().find(|t| !resolve::same_name_ci(t.org(), &slug.owner)) {
        return Err(usage(format!(
            "{foreign} is a team of {}, and only a team of {} can {}",
            foreign.org(),
            slug.owner,
            match purpose {
                TeamUse::AllowList => format!("be on {slug}'s allow-lists"),
                TeamUse::Review => format!("review pull requests in {slug}"),
            }
        )));
    }
    if let Err(e) = api.org().get(&slug.owner).await {
        // Say "a user owns it" only when that is known: a missing organization may also be
        // one this token cannot see.
        let owner_is_user = e.answered_not_found() && api.user().get(&slug.owner).await.is_ok();
        return Err(if owner_is_user {
            usage(format!(
                "{slug} belongs to the user {}, which has no teams; name users instead of \
                 ORG/TEAM",
                slug.owner
            ))
        } else {
            e.with_hint(format!(
                "could not read the organization {} to check its teams; name users instead of \
                 ORG/TEAM, or check that this token can read {}",
                slug.owner, slug.owner
            ))
        });
    }
    Ok(())
}

/// An allow-list edit (`--add-pusher`/`--remove-pusher`, `--add-allowed`/`--remove-allowed`)
/// with `@me` resolved: the logins and team names to add and to remove.
///
/// Forgejo keeps an allow-list as two lists, logins and team names (without the organization,
/// which [`check_teams`] has already held to the repository's owner).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AllowListEdit {
    add_users: Vec<String>,
    remove_users: Vec<String>,
    add_teams: Vec<String>,
    remove_teams: Vec<String>,
}

impl AllowListEdit {
    /// `edit` with `@me` resolved, in one `GET /user` however many say it (none when nobody
    /// does). Call [`SetEdit::validate`] on `edit` first.
    ///
    /// `@me` and a login can name one user, so the resolved lists are checked again: the same
    /// user or team added and removed is the cancel-out usage error `flag` names (`pusher`).
    pub async fn resolve(api: &Api, edit: SetEdit<'_, Principal>, flag: &str) -> Result<Self> {
        let side = async |list: &[Principal]| -> Result<(Vec<String>, Vec<String>)> {
            let (users, teams) = Principal::split(list);
            let users: Vec<UserArg> = users.into_iter().cloned().collect();
            let teams = teams.iter().map(|t| t.team().to_owned()).collect();
            Ok((resolve_users(api, &users).await?, teams))
        };
        let (add_users, add_teams) = side(edit.add).await?;
        let (remove_users, remove_teams) = side(edit.remove).await?;
        SetEdit::new(&add_users, &remove_users).validate(flag, Compare::IgnoreCase)?;
        SetEdit::new(&add_teams, &remove_teams).validate(flag, Compare::IgnoreCase)?;
        Ok(Self { add_users, remove_users, add_teams, remove_teams })
    }

    /// The `(logins, teams)` an allow-list holds after this edit, from what it holds now (empty
    /// for a new rule). Logins and team names compare ignoring case, as Forgejo's do.
    pub fn apply(&self, users: &[String], teams: &[String]) -> (Vec<String>, Vec<String>) {
        (
            SetEdit::new(&self.add_users, &self.remove_users)
                .apply(users.to_vec(), Compare::IgnoreCase),
            SetEdit::new(&self.add_teams, &self.remove_teams)
                .apply(teams.to_vec(), Compare::IgnoreCase),
        )
    }

    /// The values `--remove-X` names that the allow-list `(users, teams)` does not hold: a
    /// removal that would change nothing, which the caller refuses rather than reporting
    /// success for.
    pub fn absent_removals(&self, users: &[String], teams: &[String]) -> Vec<String> {
        let absent = |wanted: &[String], held: &[String]| -> Vec<String> {
            wanted
                .iter()
                .filter(|w| !held.iter().any(|h| resolve::same_name_ci(h, w)))
                .cloned()
                .collect()
        };
        let mut out = absent(&self.remove_users, users);
        out.extend(absent(&self.remove_teams, teams).into_iter().map(|t| format!("team {t}")));
        out
    }

    /// Warn (on stderr, always) that changing the allow-list `rule` has may shorten it by more than
    /// was asked: it is sent whole, and Forgejo shows only the users and teams on it who can read
    /// the repository, so whoever else is on it cannot be sent back.
    pub fn warn_hidden(&self, rule: &str) {
        if self.is_empty() {
            return;
        }
        crate::cmd::support::warn(&format!(
            "warning: Forgejo does not show the names on an allow-list that have no access to the \
             repository, so if {rule} has any, this edit takes them off it"
        ));
    }

    fn is_empty(&self) -> bool {
        self.add_users.is_empty() && self.add_teams.is_empty() && !self.removes()
    }

    /// Whether the edit removes anything.
    pub fn removes(&self) -> bool {
        !(self.remove_users.is_empty() && self.remove_teams.is_empty())
    }

    /// The users and teams (`team NAME`) this edit added that the allow-list `(users, teams)`
    /// the server answered with does not hold.
    pub fn dropped(&self, users: &[String], teams: &[String]) -> Vec<String> {
        let kept =
            |held: &[String], name: &str| held.iter().any(|h| resolve::same_name_ci(h, name));
        self.add_users
            .iter()
            .filter(|u| !kept(users, u))
            .cloned()
            .chain(self.add_teams.iter().filter(|t| !kept(teams, t)).map(|t| format!("team {t}")))
            .collect()
    }

    /// Warn (on stderr, always) about each of [`AllowListEdit::dropped`]: Forgejo leaves out a user
    /// or a team whose access to the repository is not enough, without an error. `rule` names the
    /// rule in the warning, and `needs` the access it takes.
    pub fn warn_dropped(&self, users: &[String], teams: &[String], rule: &str, needs: &str) {
        for name in self.dropped(users, teams) {
            crate::cmd::support::warn(&format!(
                "warning: the allow-list of {rule} that Forgejo answered with does not have {name}; \
                 {needs}"
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing;

    fn branch_rule(rule_name: &str) -> BranchProtection {
        BranchProtection { rule_name: rule_name.to_owned(), ..BranchProtection::default() }
    }

    /// The repository the rules are looked up in.
    fn slug() -> RepoSlug {
        RepoSlug::new("o", "r")
    }

    fn tag_rule(id: i64, pattern: &str) -> TagProtection {
        TagProtection { id, name_pattern: pattern.to_owned(), ..TagProtection::default() }
    }

    fn name(s: &str) -> RefName {
        s.parse().expect("a valid name")
    }

    /// Bug this prevents: a rule Forgejo keeps and cannot read, after which nobody can make any tag.
    #[test]
    fn a_tag_pattern_forgejo_cannot_read_is_refused() {
        for bad in ["/^v[0-9/", "/(v/", "/v**/", "v["] {
            let said = RulePattern::of_tags(bad).expect_err(bad).to_string();
            assert!(said.contains("Forgejo cannot read the"), "{bad}: {said}");
        }
        for good in ["/^v[0-9]+$/", "/", "v*", "/v[a]"] {
            assert_eq!(RulePattern::of_tags(good).expect(good).as_str(), good);
        }
    }

    #[test]
    fn exactly_escapes_glob_metacharacters() {
        assert_eq!(RulePattern::exactly(&name("feat{a,b}")).as_str(), r"feat\{a,b\}");
        assert_eq!(escape("feat[1]"), r"feat\[1\]");
        assert_eq!(escape("a*b?"), r"a\*b\?");
        assert_eq!(RulePattern::exactly(&name("main")).as_str(), "main");
        assert!(RulePattern::glob("  ").is_err());
        assert_eq!(
            RulePattern::glob("release/*").map(|p| p.to_string()).ok().as_deref(),
            Some("release/*")
        );
    }

    #[test]
    fn a_glob_forgejo_cannot_read_is_refused() {
        for ok in
            ["v*", "**", "{a,b}", "[abc]", "[!abc]", "[a-z]", "[!a-z]x", r"\[", "a]", "v?", r"[\!]"]
        {
            assert!(RulePattern::glob(ok).is_ok(), "{ok}");
        }
        for bad in ["v[", "[a", "[]", "[!]", "[z-a]", "[a-z0-9]", r"[\]"] {
            assert!(RulePattern::glob(bad).is_err(), "{bad}");
        }
    }

    /// **Security.** A URL pasted for a pattern is refused without its password repeated.
    #[test]
    fn a_url_is_not_a_pattern() {
        let refusal = RulePattern::glob("https://bob:hunter2@h.test/o/r").expect_err("a URL");
        assert!(!refusal.to_string().contains("hunter2"), "{refusal}");
    }

    #[test]
    fn find_prefers_the_exact_pattern_then_the_escaped_form() {
        let rules = [branch_rule("feat{a,b}"), branch_rule(r"feat\{a,b\}")];
        // Typed as stored, the glob rule is the one meant.
        let lit = RuleLookup::LiteralBranch;
        assert_eq!(
            find(&rules, lit("feat{a,b}"), &slug()).unwrap().map(Rule::pattern),
            Some("feat{a,b}")
        );
        let only_escaped = [branch_rule(r"feat\{a,b\}")];
        assert_eq!(
            find(&only_escaped, lit("feat{a,b}"), &slug()).unwrap().map(Rule::pattern),
            Some(r"feat\{a,b\}")
        );
        assert!(find(&only_escaped, lit("main"), &slug()).unwrap().is_none());
    }

    /// Names before globs and the older glob first, as the server lists them; case matters to a glob
    /// alone.
    #[test]
    fn the_rule_that_applies_is_the_first_listed_that_matches() {
        let rules = ["Main", "release/**", "release/*", "v*"].map(branch_rule);
        let applied = |name| applied(&rules, name).map(Rule::pattern);
        assert_eq!(applied("main"), Some("Main"));
        assert_eq!(applied("release/1"), Some("release/**"));
        assert_eq!(applied("V1"), None);
        assert_eq!(before(&rules, "**"), ["Main", "release/**", "release/*", "v*"]);
        assert_eq!(before(&rules, "release/*"), ["release/**"], "those listed after it do not");
        assert_eq!(before(&rules, "m*"), ["Main"]);
        assert!(before(&rules, "x/*").is_empty());
    }

    /// A tag rule's pattern is a glob whatever is in it, and so told by case.
    #[test]
    fn only_a_branch_rule_is_found_ignoring_case() {
        let main = RulePattern::glob("main").expect("a name");
        let find_main = RuleLookup::Pattern(&main);
        assert!(find(&[branch_rule("Main")], find_main, &slug()).unwrap().is_some());
        assert!(find(&[tag_rule(1, "Main")], find_main, &slug()).unwrap().is_none());
        let glob = RulePattern::glob("M*").expect("a glob");
        assert!(find(&[branch_rule("m*")], RuleLookup::Pattern(&glob), &slug()).unwrap().is_none());
    }

    /// `--pattern 'feat{a,b}'` (a glob for `feata` and `featb`) must not
    /// find, and edit, the rule for the one branch called `feat{a,b}`.
    #[test]
    fn a_pattern_matches_only_exactly() {
        let only_escaped = [branch_rule(r"feat\{a,b\}")];
        let glob = RulePattern::glob("feat{a,b}").expect("a glob");
        assert!(find(&only_escaped, RuleLookup::Pattern(&glob), &slug()).unwrap().is_none());
        let exact = RulePattern::exactly(&name("feat{a,b}"));
        assert!(find(&only_escaped, RuleLookup::Pattern(&exact), &slug()).unwrap().is_some());
    }

    #[test]
    fn find_reports_ambiguity_with_every_key() {
        let rules = [tag_rule(3, "v*"), tag_rule(9, "v*")];
        let v = RulePattern::glob("v*").expect("a glob");
        let err =
            find(&rules, RuleLookup::Pattern(&v), &slug()).expect_err("two rules for one pattern");
        assert_eq!(err.exit_code(), 2);
        let text = err.to_string();
        assert!(text.contains('3') && text.contains('9'), "{text}");
        assert!(text.contains("repos/o/r/tag_protections/3"), "{text}");
    }

    /// A regular expression is one between slashes, for a tag rule alone.
    #[test]
    fn a_tag_pattern_may_be_a_regular_expression() {
        assert_eq!(RulePattern::of_tags(" v* ").unwrap().as_str(), "v*");
        assert!(RulePattern::of_tags("/^v[0-9a-f]+$/").is_ok());
        for bad in ["", " ", "v[", "/v["] {
            assert!(RulePattern::of_tags(bad).is_err(), "{bad:?}");
        }
        assert_eq!(RulePattern::as_stored("v[").unwrap().as_str(), "v[");
    }

    #[test]
    fn require_misses_list_the_patterns_there_are() {
        let rules = [branch_rule("v*"), branch_rule("release-*")];
        let x = RulePattern::glob("x*").expect("a glob");
        let err = require(&rules, RuleLookup::Pattern(&x), &RepoSlug::new("o", "r"))
            .expect_err("no such rule");
        assert_eq!(err.exit_code(), 2);
        insta::assert_snapshot!(err.to_string(), @r#"o/r has no branch protection rule for "x*"; it has: release-*, v*"#);
    }

    fn principals(list: &[&str]) -> Vec<Principal> {
        list.iter().map(|s| s.parse().expect(s)).collect()
    }

    #[tokio::test]
    async fn check_teams_refuses_another_orgs_team_and_a_user_owned_repo_before_any_write() {
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/orgs/alice",
            Canned::json(404, r#"{"message":"org does not exist"}"#),
        );
        let fake = Arc::new(testing::on(
            fake,
            "GET",
            "/api/v1/users/alice",
            Canned::json(200, r#"{"id":2,"login":"alice"}"#),
        ));
        let api = testing::api(fake.clone());
        let slug = RepoSlug::new("alice", "r");

        // No team named: nothing to ask.
        let users = principals(&["bob", "@me"]);
        check_teams(&api, &slug, &users.iter().collect::<Vec<_>>()).await.unwrap();
        assert_eq!(fake.call_count(), 0);

        let other = principals(&["acme/release"]);
        let err = check_teams(&api, &slug, &other.iter().collect::<Vec<_>>()).await.unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("acme"), "{err}");
        assert_eq!(fake.call_count(), 0, "another org's team is refused without asking");

        let own = principals(&["alice/release"]);
        let err = check_teams(&api, &slug, &own.iter().collect::<Vec<_>>()).await.unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("belongs to the user alice"), "{err}");
        assert!(fake.calls().iter().all(|c| c.method == "GET"), "{:?}", fake.calls());
    }

    /// An organization that cannot be read is not called a user: the server's error stays, with
    /// a hint, unless the owner is known to be a user.
    #[tokio::test]
    async fn check_teams_does_not_call_an_unreadable_org_a_user() {
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/orgs/acme",
            Canned::json(404, r#"{"message":"org does not exist"}"#),
        );
        let fake = Arc::new(testing::on(
            fake,
            "GET",
            "/api/v1/users/acme",
            Canned::json(404, r#"{"message":"user does not exist"}"#),
        ));
        let api = testing::api(fake);
        let teams = principals(&["acme/release"]);
        let err = check_teams(&api, &RepoSlug::new("acme", "r"), &teams.iter().collect::<Vec<_>>())
            .await
            .unwrap_err();
        let text =
            forgejo_core::error::render::render(&err, forgejo_core::error::render::Color::Never);
        assert!(!text.contains("belongs to the user"), "{text}");
        assert!(text.contains("could not read the organization acme"), "{text}");
    }

    fn edit_of(add: &[&str], remove: &[&str]) -> AllowListEdit {
        let owned = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        AllowListEdit {
            add_users: owned(add),
            remove_users: owned(remove),
            add_teams: vec!["ops".to_owned()],
            remove_teams: vec![],
        }
    }

    /// What the server dropped from an allow-list is named, users and teams alike.
    #[test]
    fn dropped_names_each_addition_the_server_did_not_keep() {
        let edit = edit_of(&["alice", "bob"], &[]);
        assert_eq!(edit.dropped(&["ALICE".to_owned()], &[]), ["bob", "team ops"]);
        assert!(
            edit.dropped(&["alice".to_owned(), "bob".to_owned()], &["ops".to_owned()]).is_empty()
        );
    }

    /// `@me` and the login it resolves to cancel out like any other pair.
    #[tokio::test]
    async fn me_and_my_login_cancel_out_after_resolving() {
        let fake = Arc::new(testing::on(
            testing::transport(),
            "GET",
            "/api/v1/user",
            Canned::json(200, r#"{"id":1,"login":"tester"}"#),
        ));
        let add = principals(&["@me"]);
        let remove = principals(&["Tester"]);
        let err =
            AllowListEdit::resolve(&testing::api(fake), SetEdit::new(&add, &remove), "pusher")
                .await
                .unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("cancel out"), "{err}");
    }
}
