//! Versions, and the one decision made from them.
//!
//! Hand-rolled rather than the `semver` crate: the whole need is "parse `v0.3.5`, compare two of
//! them", the tags this project cuts are plain `vX.Y.Z`, and a dependency in the shipped binary
//! has to pay for itself.

use std::cmp::Ordering;
use std::fmt;

/// A release version: `X.Y.Z`, optionally with a `-prerelease` suffix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Option<String>,
}

impl Version {
    /// Parse `0.3.5` or `v0.3.5`.
    ///
    /// Strict on purpose. The result is spliced into a download URL, so anything that is not
    /// digits and dots (plus an alphanumeric prerelease) is refused here rather than escaped
    /// there: `fjo upgrade ../../x` must be a usage error, not a request.
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.strip_prefix('v').unwrap_or(s);
        let (core, pre) = match s.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (s, None),
        };
        let mut parts = core.split('.');
        let (major, minor, patch) = (parts.next()?, parts.next()?, parts.next()?);
        if parts.next().is_some() {
            return None;
        }
        let pre = match pre {
            Some(p) if is_prerelease(p) => Some(p.to_owned()),
            Some(_) => return None,
            None => None,
        };
        Some(Self { major: number(major)?, minor: number(minor)?, patch: number(patch)?, pre })
    }

    /// The tag this version is released under: `v0.3.5`.
    pub fn tag(&self) -> String {
        format!("v{self}")
    }
}

/// One numeric component. No sign, no whitespace, no empty string, and short enough that it
/// cannot overflow — `u64::from_str` alone accepts a leading `+`.
fn number(s: &str) -> Option<u64> {
    if s.is_empty() || s.len() > 9 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn is_prerelease(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        && !s.starts_with('.')
        && !s.ends_with('.')
        && !s.contains("..")
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        match &self.pre {
            Some(pre) => write!(f, "-{pre}"),
            None => Ok(()),
        }
    }
}

impl Ord for Version {
    /// Numeric on the three components; a prerelease sorts **below** the release it precedes.
    ///
    /// Two prereleases of the same version compare as strings. That is not full semver
    /// precedence (`rc.10` sorts below `rc.9`), and it does not need to be: prereleases are
    /// never chosen as "the newest release", so the only comparison that reaches here is one
    /// the user asked for by naming both versions.
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => a.cmp(b),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// What to do about a target version, given the one that is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Download and install the target.
    Install,
    /// The target is what is already running. Nothing to do.
    Current,
    /// The newest release is **older** than what is running — a build from `main`, say.
    /// Nothing to do, and never a reason to install: nobody typed a version.
    Ahead,
}

/// Decide.
///
/// `explicit` is whether the user named the version. That is the whole difference between an
/// upgrade and a rollback: an older version is installed only when it was asked for by name,
/// never because the release list happened to end below the running build. `--force` covers
/// exactly one case, reinstalling the version that is already there; it does not turn "the
/// newest release is older" into a downgrade.
pub fn decide(current: &Version, target: &Version, explicit: bool, force: bool) -> Decision {
    match target.cmp(current) {
        Ordering::Equal if force => Decision::Install,
        Ordering::Equal => Decision::Current,
        Ordering::Greater => Decision::Install,
        Ordering::Less if explicit => Decision::Install,
        Ordering::Less => Decision::Ahead,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap_or_else(|| panic!("{s} should parse"))
    }

    #[test]
    fn a_leading_v_is_optional_and_the_tag_always_has_one() {
        assert_eq!(v("v0.3.4"), v("0.3.4"));
        assert_eq!(v("0.3.4").tag(), "v0.3.4");
        assert_eq!(v("v0.3.4").to_string(), "0.3.4");
        assert_eq!(v("v1.0.0-rc.1").tag(), "v1.0.0-rc.1");
    }

    /// Bug this prevents: a version argument reaching a download URL with something in it that
    /// is not a version. Each of these would otherwise be a path segment.
    #[test]
    fn anything_that_is_not_a_version_is_refused() {
        for bad in [
            "",
            "v",
            "latest",
            "0.3",
            "0.3.4.5",
            "v0.3.x",
            "0.3.4/",
            "../0.3.4",
            "0.3.4 ",
            "+0.3.4",
            "0.-3.4",
            "v0.3.4-",
            "v0.3.4-a/b",
            "v0.3.4-..",
            "gea-v0.2.4",
            "vv0.3.4",
            "0.3.4+build",
            "0.3.99999999999",
        ] {
            assert_eq!(Version::parse(bad), None, "{bad:?} must not parse");
        }
    }

    /// Bug this prevents: comparing versions as strings, where `0.10.0` sorts below `0.9.0`.
    #[test]
    fn components_compare_as_numbers() {
        assert!(v("0.10.0") > v("0.9.0"));
        assert!(v("0.3.10") > v("0.3.9"));
        assert!(v("1.0.0") > v("0.99.99"));
        assert!(v("1.0.0") > v("1.0.0-rc.1"), "a prerelease precedes its release");
        assert!(v("1.0.0-rc.1") > v("0.9.9"));
        assert_eq!(v("0.3.4").cmp(&v("v0.3.4")), Ordering::Equal);
    }

    #[test]
    fn the_newest_release_is_installed_only_when_it_is_newer() {
        let current = v("0.3.4");
        assert_eq!(decide(&current, &v("0.3.5"), false, false), Decision::Install);
        assert_eq!(decide(&current, &v("0.3.4"), false, false), Decision::Current);
        assert_eq!(decide(&current, &v("0.3.3"), false, false), Decision::Ahead);
    }

    /// A rollback: an older version installs when it is named, and only then.
    #[test]
    fn an_older_version_is_installed_when_it_is_named() {
        let current = v("0.3.4");
        assert_eq!(decide(&current, &v("0.3.3"), true, false), Decision::Install);
        assert_eq!(decide(&current, &v("0.3.5"), true, false), Decision::Install);
        assert_eq!(decide(&current, &v("0.3.4"), true, false), Decision::Current);
    }

    /// `--force` reinstalls the same version. It is not a licence to downgrade to whatever the
    /// release list ends at: that takes a version on the command line.
    #[test]
    fn force_reinstalls_the_same_version_and_nothing_more() {
        let current = v("0.3.4");
        assert_eq!(decide(&current, &v("0.3.4"), false, true), Decision::Install);
        assert_eq!(decide(&current, &v("0.3.4"), true, true), Decision::Install);
        assert_eq!(decide(&current, &v("0.3.3"), false, true), Decision::Ahead);
    }
}
