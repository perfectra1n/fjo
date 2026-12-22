//! A team's access to one repository unit: `--unit repo.code=write`.
//!
//! Forgejo grants a team access per unit (`units_map`, unit → level). The unit names and the
//! levels are a closed set, so they are typed here and refused at the clap boundary: Forgejo refuses
//! neither, but stores a unit name it does not know as a unit without a name.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use forgejo_core::error::{Result, usage};

use super::Refusal;

/// One of Forgejo's team units. Parsed from its API name (`repo.code`) or the short form (`code`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TeamUnit {
    Code,
    Issues,
    ExtIssues,
    Pulls,
    Releases,
    Wiki,
    ExtWiki,
    Projects,
    Packages,
    Actions,
}

impl TeamUnit {
    /// Every unit, in the order Forgejo lists them.
    pub const ALL: [Self; 10] = [
        Self::Code,
        Self::Issues,
        Self::ExtIssues,
        Self::Pulls,
        Self::Releases,
        Self::Wiki,
        Self::ExtWiki,
        Self::Projects,
        Self::Packages,
        Self::Actions,
    ];

    /// The name `units_map` uses.
    pub fn api_name(self) -> &'static str {
        match self {
            Self::Code => "repo.code",
            Self::Issues => "repo.issues",
            Self::ExtIssues => "repo.ext_issues",
            Self::Pulls => "repo.pulls",
            Self::Releases => "repo.releases",
            Self::Wiki => "repo.wiki",
            Self::ExtWiki => "repo.ext_wiki",
            Self::Projects => "repo.projects",
            Self::Packages => "repo.packages",
            Self::Actions => "repo.actions",
        }
    }

    /// A link to an external tracker or wiki, which a team can at most read.
    pub fn is_external(self) -> bool {
        match self {
            Self::ExtIssues | Self::ExtWiki => true,
            Self::Code
            | Self::Issues
            | Self::Pulls
            | Self::Releases
            | Self::Wiki
            | Self::Projects
            | Self::Packages
            | Self::Actions => false,
        }
    }

    /// The highest level this unit takes: `read` for an external one, `write` otherwise.
    fn cap(self, level: UnitLevel) -> UnitLevel {
        if self.is_external() && level == UnitLevel::Write { UnitLevel::Read } else { level }
    }
}

impl fmt::Display for TeamUnit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.api_name())
    }
}

impl FromStr for TeamUnit {
    type Err = Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Refusal> {
        let short = s.strip_prefix("repo.").unwrap_or(s);
        Self::ALL
            .into_iter()
            .find(|u| u.api_name().strip_prefix("repo.") == Some(short))
            .ok_or_else(|| {
                let names: Vec<&str> = Self::ALL.iter().map(|u| u.api_name()).collect();
                Refusal::new(format!("{s:?} is not a team unit; use one of {}", names.join(", ")))
            })
    }
}

/// How much of a unit a team may do. `admin` is not one: Forgejo's admin permission covers every
/// unit at once, so it is `--permission admin`, never a unit's level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum UnitLevel {
    None,
    Read,
    Write,
}

impl UnitLevel {
    /// The word `units_map` uses.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Read => "read",
            Self::Write => "write",
        }
    }
}

impl FromStr for UnitLevel {
    type Err = Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Refusal> {
        match s {
            "none" => Ok(Self::None),
            "read" => Ok(Self::Read),
            "write" => Ok(Self::Write),
            "admin" | "owner" => Err(Refusal::new(format!(
                "{s} is not a unit level: it covers every unit, so give it with --permission \
                 instead; a unit takes none, read or write"
            ))),
            other => Err(Refusal::new(format!(
                "{other:?} is not a unit level; a unit takes none, read or write"
            ))),
        }
    }
}

/// `--unit repo.code=write`, or a bare `--unit repo.code` meaning "at `--permission`'s level".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitGrant {
    pub unit: TeamUnit,
    pub level: Option<UnitLevel>,
}

impl FromStr for UnitGrant {
    type Err = Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Refusal> {
        let (unit, level) = match s.split_once('=') {
            Some((unit, level)) => (unit.parse::<TeamUnit>()?, Some(level.parse::<UnitLevel>()?)),
            None => (s.parse::<TeamUnit>()?, None),
        };
        if unit.is_external() && level == Some(UnitLevel::Write) {
            return Err(Refusal::new(format!(
                "{unit} links to an external site, which a team can at most read; use \
                 {unit}=read or {unit}=none"
            )));
        }
        Ok(Self { unit, level })
    }
}

/// `grants` over `current` (named units change, `none` takes one away, the rest keep their
/// level), with a bare grant at `default`. A bare grant with no `default`, or the same unit named
/// twice at different levels, is a usage error. An external unit given `write` by `default` gets
/// `read`, the most it takes.
pub fn merge_units(
    current: &BTreeMap<String, String>,
    grants: &[UnitGrant],
    default: Option<UnitLevel>,
) -> Result<BTreeMap<String, String>> {
    let mut named: BTreeMap<TeamUnit, UnitLevel> = BTreeMap::new();
    for grant in grants {
        let level = match grant.level.or(default) {
            Some(level) => grant.unit.cap(level),
            None => {
                return Err(usage(format!(
                    "--unit {} needs a level: write --unit {}=read (or write, or none), or pass \
                     --permission",
                    grant.unit, grant.unit
                )));
            }
        };
        match named.insert(grant.unit, level) {
            Some(earlier) if earlier != level => {
                return Err(usage(format!(
                    "--unit names {} twice, at {} and at {}; name it once",
                    grant.unit,
                    earlier.as_str(),
                    level.as_str()
                )));
            }
            Some(_) | None => {}
        }
    }
    let mut merged = current.clone();
    for (unit, level) in named {
        merged.insert(unit.api_name().to_owned(), level.as_str().to_owned());
    }
    Ok(merged)
}

/// `current` with every unit the team can reach set to `level` (what `--permission` means once a
/// team has per-unit levels). A unit at `none` stays at `none`, so changing a level never quietly
/// grants a unit the team was kept out of, and an external unit gets at most `read`, as
/// [`merge_units`] gives it.
pub fn relevel(current: &BTreeMap<String, String>, level: &str) -> BTreeMap<String, String> {
    current
        .iter()
        .map(|(unit, old)| {
            let external = unit.parse::<TeamUnit>().is_ok_and(TeamUnit::is_external);
            let access = match level.parse::<UnitLevel>() {
                _ if old == UnitLevel::None.as_str() => old.as_str(),
                Ok(UnitLevel::Write) if external => UnitLevel::Read.as_str(),
                Ok(_) | Err(_) => level,
            };
            (unit.clone(), access.to_owned())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: `team edit --permission write` raised an external tracker or wiki to
    /// `write`, the level `--unit` refuses for them.
    #[test]
    fn relevel_keeps_none_and_caps_external_units_at_read() {
        let current: BTreeMap<String, String> = [
            ("repo.code", "read"),
            ("repo.ext_issues", "read"),
            ("repo.ext_wiki", "none"),
            ("repo.wiki", "none"),
        ]
        .into_iter()
        .map(|(u, l)| (u.to_owned(), l.to_owned()))
        .collect();
        let got = relevel(&current, "write");
        let want: Vec<(&str, &str)> = vec![
            ("repo.code", "write"),
            ("repo.ext_issues", "read"),
            ("repo.ext_wiki", "none"),
            ("repo.wiki", "none"),
        ];
        assert_eq!(got.iter().map(|(u, l)| (u.as_str(), l.as_str())).collect::<Vec<_>>(), want);
        assert_eq!(relevel(&current, "read")["repo.code"], "read");
    }

    #[test]
    fn a_grant_parses_typed_or_is_refused_at_the_boundary() {
        let ok = |s: &str| s.parse::<UnitGrant>().unwrap();
        assert_eq!(
            ok("repo.code=write"),
            UnitGrant { unit: TeamUnit::Code, level: Some(UnitLevel::Write) }
        );
        assert_eq!(
            ok("code=read"),
            UnitGrant { unit: TeamUnit::Code, level: Some(UnitLevel::Read) }
        );
        assert_eq!(
            ok("wiki=none"),
            UnitGrant { unit: TeamUnit::Wiki, level: Some(UnitLevel::None) }
        );
        assert_eq!(ok("repo.ext_wiki"), UnitGrant { unit: TeamUnit::ExtWiki, level: None });

        let refused = |s: &str| s.parse::<UnitGrant>().unwrap_err().to_string();
        assert!(
            refused("repo.code=admin").contains("--permission"),
            "{}",
            refused("repo.code=admin")
        );
        assert!(refused("nope=read").contains("repo.code"), "{}", refused("nope=read"));
        assert!(refused("code=sometimes").contains("none, read or write"));
        assert!(refused("ext_issues=write").contains("at most read"));
    }

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
    }

    #[test]
    fn named_units_change_and_the_rest_keep_their_level() {
        let current = map(&[("repo.code", "read"), ("repo.issues", "read")]);
        let grants = ["repo.code=write".parse().unwrap(), "wiki=none".parse().unwrap()];
        assert_eq!(
            merge_units(&current, &grants, None).unwrap(),
            map(&[("repo.code", "write"), ("repo.issues", "read"), ("repo.wiki", "none")])
        );
    }

    #[test]
    fn a_bare_unit_takes_the_default_level_and_needs_one() {
        let grants = ["code".parse().unwrap(), "ext_wiki".parse().unwrap()];
        assert_eq!(
            merge_units(&BTreeMap::new(), &grants, Some(UnitLevel::Write)).unwrap(),
            map(&[("repo.code", "write"), ("repo.ext_wiki", "read")])
        );
        let e = merge_units(&BTreeMap::new(), &grants, None).unwrap_err();
        assert!(e.to_string().contains("--permission"), "{e}");
    }

    #[test]
    fn the_same_unit_twice_at_different_levels_is_refused() {
        let grants = ["code=read".parse().unwrap(), "repo.code=write".parse().unwrap()];
        assert_eq!(merge_units(&BTreeMap::new(), &grants, None).unwrap_err().exit_code(), 2);
        let same = ["code=read".parse().unwrap(), "repo.code=read".parse().unwrap()];
        assert!(merge_units(&BTreeMap::new(), &same, None).is_ok());
    }
}
