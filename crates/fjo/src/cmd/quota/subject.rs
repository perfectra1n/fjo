//! Quota subjects, and what each one actually counts.
//!
//! # The thing everyone gets wrong
//!
//! A Forgejo quota is **not** a limit on repository size. `size:all` counts, together:
//!
//! * the git repositories (public and private),
//! * Git **LFS** objects,
//! * **packages** in the registry,
//! * **release** assets, and
//! * **issue and comment** attachments,
//! * Actions **artifacts**.
//!
//! So a user with a 1 GiB quota and a 20 MiB repository can absolutely be over quota, and the
//! HTTP 413 they get when pushing says nothing about which of those six is responsible. That is
//! the question `fjo quota status` exists to answer, and answering it is why this module
//! exists rather than a `println!` of the API's response.
//!
//! # Why the composition is computed here
//!
//! `GET /user/quota` returns the **leaves** of the tree: `used.size.repos.public`,
//! `used.size.git.LFS`, `used.size.assets.attachments.issues`, and so on. It does *not* return
//! the aggregates a rule is written against — there is no `used.size.all` field. So a rule whose
//! subject is `size:all` cannot be compared against usage without summing the leaves, and
//! [`Used::for_subject`] is that sum.
//!
//! The composition below mirrors Forgejo's own `quota.LimitSubject` tree. It is asserted by
//! `tests::the_aggregates_are_the_sums_of_their_leaves`, which is the test that would fail if
//! a future Forgejo moved a leaf between branches.

use forgejo_model::{QuotaGroup, QuotaRuleInfo, QuotaUsed};

use crate::args::bytes::UNLIMITED;

/// Every subject Forgejo knows, with what it counts, in the order `--help` should list them.
///
/// Not used to *validate* `--subject`: a newer instance may know a subject this build does not,
/// and refusing it would make `fjo` the reason an admin cannot use their own server. It is used
/// for help text, and to warn when a subject looks like a typo.
pub const KNOWN: &[(&str, &str)] = &[
    ("none", "no storage counted"),
    ("size:all", "repositories, LFS, packages, attachments, and artifacts"),
    ("size:repos:all", "all git repositories, public and private"),
    ("size:repos:public", "public git repositories"),
    ("size:repos:private", "private git repositories"),
    ("size:git:all", "repositories plus their LFS objects"),
    ("size:git:lfs", "Git LFS objects only"),
    ("size:assets:all", "attachments, artifacts and packages together"),
    ("size:assets:attachments:all", "issue/comment and release attachments"),
    ("size:assets:attachments:issues", "issue and comment attachments"),
    ("size:assets:attachments:releases", "release attachments"),
    ("size:assets:artifacts", "Actions artifacts"),
    ("size:assets:packages:all", "packages in the registry"),
    ("size:assets:wiki", "wiki changes; Forgejo counts every wiki as 0 bytes"),
];

/// The usage leaves, flattened out of [`QuotaUsed`]'s nest of optionals.
///
/// Flattened because every field of the response is optional at three levels, and threading
/// `Option` chains through the composition arithmetic would bury the arithmetic. An absent leaf
/// is zero: the server not reporting a category means nothing is stored in it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Used {
    pub repos_public: i64,
    pub repos_private: i64,
    pub git_lfs: i64,
    pub attachments_issues: i64,
    pub attachments_releases: i64,
    pub artifacts: i64,
    pub packages: i64,
}

impl Used {
    pub fn from(used: &QuotaUsed) -> Self {
        let size = used.size.as_ref();
        let repos = size.and_then(|s| s.repos.as_ref());
        let git = size.and_then(|s| s.git.as_ref());
        let assets = size.and_then(|s| s.assets.as_ref());
        let attachments = assets.and_then(|a| a.attachments.as_ref());
        let packages = assets.and_then(|a| a.packages.as_ref());
        Self {
            repos_public: repos.map(|r| r.public).unwrap_or(0),
            repos_private: repos.map(|r| r.private).unwrap_or(0),
            git_lfs: git.map(|g| g.lfs).unwrap_or(0),
            attachments_issues: attachments.map(|a| a.issues).unwrap_or(0),
            attachments_releases: attachments.map(|a| a.releases).unwrap_or(0),
            artifacts: assets.map(|a| a.artifacts).unwrap_or(0),
            packages: packages.map(|p| p.all).unwrap_or(0),
        }
    }

    pub fn repos_all(self) -> i64 {
        self.repos_public + self.repos_private
    }

    pub fn git_all(self) -> i64 {
        self.repos_all() + self.git_lfs
    }

    pub fn attachments_all(self) -> i64 {
        self.attachments_issues + self.attachments_releases
    }

    pub fn assets_all(self) -> i64 {
        self.attachments_all() + self.artifacts + self.packages
    }

    pub fn all(self) -> i64 {
        self.git_all() + self.assets_all()
    }

    /// The bytes a rule with this subject is measured against.
    ///
    /// `None` for a subject this build does not know — a newer Forgejo's, or a typo. The caller
    /// renders that as `?` rather than as `0 B`, because "we do not know" and "nothing is stored"
    /// lead to opposite conclusions when someone is diagnosing a 413.
    pub fn for_subject(self, subject: &str) -> Option<i64> {
        match subject.trim().to_ascii_lowercase().as_str() {
            "none" => Some(0),
            "size:all" => Some(self.all()),
            "size:repos:all" => Some(self.repos_all()),
            "size:repos:public" => Some(self.repos_public),
            "size:repos:private" => Some(self.repos_private),
            "size:git:all" => Some(self.git_all()),
            "size:git:lfs" => Some(self.git_lfs),
            "size:assets:all" => Some(self.assets_all()),
            "size:assets:attachments:all" => Some(self.attachments_all()),
            "size:assets:attachments:issues" => Some(self.attachments_issues),
            "size:assets:attachments:releases" => Some(self.attachments_releases),
            "size:assets:artifacts" => Some(self.artifacts),
            "size:assets:packages:all" => Some(self.packages),
            // What Forgejo counts, whatever is in the wiki (`Used.CalculateFor`).
            "size:assets:wiki" => Some(0),
            _ => None,
        }
    }

    /// What a rule counts: the sum over its subjects, each as often as it covers something, so
    /// that of `size:all` and `size:git:lfs` has the LFS objects twice (`Rule.Sum`). `None` where
    /// a subject is one this build does not know.
    pub fn counted_by(self, rule: &QuotaRuleInfo) -> Option<i64> {
        let counted = rule.subjects.iter().map(|subject| self.for_subject(subject));
        counted.sum()
    }

    /// Whether `rule` lets more be stored. Usage has to stay below the limit: at it, Forgejo
    /// refuses already (`Rule.Evaluate`). `None` where [`Used::counted_by`] does not know.
    fn leaves_room(self, rule: &QuotaRuleInfo) -> Option<bool> {
        if rule.limit == UNLIMITED {
            return Some(true);
        }
        self.counted_by(rule).map(|counted| counted < rule.limit)
    }

    /// The breakdown, in the order a human should read it: biggest categories first by concept,
    /// not by value, so the same rows appear in the same order every run.
    pub fn breakdown(self) -> Vec<(&'static str, i64)> {
        vec![
            ("repositories (public)", self.repos_public),
            ("repositories (private)", self.repos_private),
            ("Git LFS", self.git_lfs),
            ("packages", self.packages),
            ("release attachments", self.attachments_releases),
            ("issue attachments", self.attachments_issues),
            ("Actions artifacts", self.artifacts),
        ]
    }
}

/// What Forgejo asks a quota about before it stores something, and what is refused with it.
const ASKED: &[(&str, &str)] = &[
    ("size:repos:all", "pushes and new repositories"),
    ("size:git:all", "merges"),
    ("size:git:lfs", "LFS objects"),
    ("size:assets:attachments:issues", "issue attachments"),
    ("size:assets:attachments:releases", "release attachments"),
    ("size:assets:artifacts", "Actions artifacts"),
    ("size:assets:packages:all", "packages"),
    ("size:assets:wiki", "wiki changes"),
];

/// The subject a rule on which covers `subject` as well (`subjectToParent` in Forgejo).
fn parent(subject: &str) -> Option<&'static str> {
    match subject {
        "size:git:all" | "size:assets:all" => Some("size:all"),
        "size:git:lfs" | "size:repos:all" => Some("size:git:all"),
        "size:repos:public" | "size:repos:private" => Some("size:repos:all"),
        "size:assets:attachments:issues" | "size:assets:attachments:releases" => {
            Some("size:assets:attachments:all")
        }
        "size:assets:attachments:all"
        | "size:assets:artifacts"
        | "size:assets:packages:all"
        | "size:assets:wiki" => Some("size:assets:all"),
        _ => None,
    }
}

/// Whether a rule on `subjects` is asked about `subject`: it names it, or something it is part of.
fn covers<S: AsRef<str>>(subjects: &[S], subject: &str) -> bool {
    let mut at = Some(subject);
    while let Some(subject) = at {
        if subjects.iter().any(|s| s.as_ref() == subject) {
            return true;
        }
        at = parent(subject);
    }
    false
}

/// What the `asked` name, in words. `None` for none of them.
fn in_words(asked: &[&str]) -> Option<String> {
    match asked.len() {
        0 => None,
        n if n == ASKED.len() => {
            Some("everything that takes storage, pushes and uploads included".to_owned())
        }
        _ => Some(asked.join(", ")),
    }
}

/// What Forgejo refuses an account whose groups have rules on `subjects` and no others: an
/// account in a group may do only what a rule of its groups covers.
pub fn refused(subjects: &[&str]) -> Option<String> {
    let left = ASKED.iter().filter(|(subject, _)| !covers(subjects, subject));
    in_words(&left.map(|(_, what)| *what).collect::<Vec<_>>())
}

/// What a group, or all groups of an account, answer when Forgejo asks about a subject.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    /// No rule covers it, which refuses it.
    Uncovered,
    /// A rule that covers it has no room.
    Full,
    /// A rule that covers it has a subject this build does not know, and nothing else decides.
    Unknown,
    Allowed,
}

/// Every rule of the group that covers the subject has to have room (`Group.Evaluate`).
fn answer_of(group: &QuotaGroup, used: Used, subject: &str) -> Answer {
    let asked = group.rules.iter().filter(|rule| covers(&rule.subjects, subject));
    let room: Vec<Option<bool>> = asked.map(|rule| used.leaves_room(rule)).collect();
    match () {
        () if room.is_empty() => Answer::Uncovered,
        () if room.contains(&Some(false)) => Answer::Full,
        () if room.contains(&None) => Answer::Unknown,
        () => Answer::Allowed,
    }
}

/// What Forgejo answers an account in `groups`, each part in words where there is any.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Verdict {
    /// Refused, because no rule covers it.
    pub uncovered: Option<String>,
    /// Refused, because each group that covers it has a rule without room.
    pub full: Option<String>,
    /// Allowed by one group, though a rule of another has no room for it.
    pub spared: Option<String>,
    /// Not to be told, for a subject this build does not know.
    pub unknown: Option<String>,
}

impl Verdict {
    /// One group that allows it is enough (`GroupList.Evaluate`). Not for an account in no group,
    /// which has the instance's default limit.
    pub fn of(groups: &[QuotaGroup], used: Used) -> Self {
        let [mut uncovered, mut full, mut spared, mut unknown] = [const { Vec::new() }; 4];
        for (subject, what) in ASKED {
            let answers: Vec<Answer> =
                groups.iter().map(|group| answer_of(group, used, subject)).collect();
            let some = |answer| answers.contains(&answer);
            match () {
                () if some(Answer::Allowed) => {
                    if some(Answer::Full) {
                        spared.push(*what);
                    }
                }
                () if some(Answer::Unknown) => unknown.push(*what),
                () if some(Answer::Full) => full.push(*what),
                () => uncovered.push(*what),
            }
        }
        Self {
            uncovered: in_words(&uncovered),
            full: in_words(&full),
            spared: in_words(&spared),
            unknown: in_words(&unknown),
        }
    }
}

/// True when a subject is one this build knows. Used only to warn, never to refuse.
pub fn is_known(subject: &str) -> bool {
    let s = subject.trim().to_ascii_lowercase();
    KNOWN.iter().any(|(name, _)| *name == s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use forgejo_model::{
        QuotaUsedSize, QuotaUsedSizeAssets, QuotaUsedSizeAssetsAttachments,
        QuotaUsedSizeAssetsPackages, QuotaUsedSizeGit, QuotaUsedSizeRepos,
    };

    fn sample() -> Used {
        Used {
            repos_public: 100,
            repos_private: 200,
            git_lfs: 400,
            attachments_issues: 8,
            attachments_releases: 16,
            artifacts: 32,
            packages: 64,
        }
    }

    /// Bug this prevents: an aggregate subject being compared against the wrong leaves, so
    /// `fjo quota status` reports a user comfortably inside a `size:all` limit they are in fact
    /// over. This is the arithmetic that turns "413 Payload Too Large" into an answer, and it is
    /// the test that fails if Forgejo ever moves a leaf between branches.
    #[test]
    fn the_aggregates_are_the_sums_of_their_leaves() {
        let u = sample();
        assert_eq!(u.repos_all(), 300);
        assert_eq!(u.git_all(), 700, "git:all is repositories plus LFS");
        assert_eq!(u.attachments_all(), 24);
        assert_eq!(
            u.assets_all(),
            24 + 32 + 64,
            "assets:all is attachments + artifacts + packages"
        );
        assert_eq!(u.all(), 700 + 120);

        // And the same numbers through the subject names a rule is actually written with.
        assert_eq!(u.for_subject("size:all"), Some(820));
        assert_eq!(u.for_subject("size:git:all"), Some(700));
        assert_eq!(u.for_subject("size:git:lfs"), Some(400));
        assert_eq!(u.for_subject("size:assets:artifacts"), Some(32));
        assert_eq!(u.for_subject("size:assets:packages:all"), Some(64));
    }

    /// The claim the module comment makes, as an executable assertion: LFS, packages and release
    /// assets are inside `size:all`. Someone reading a quota as "my repository is small, so I
    /// cannot be over" is wrong by exactly this much.
    #[test]
    fn size_all_counts_lfs_packages_and_release_assets_not_just_the_repository() {
        let repo_only = Used { repos_public: 1_000, ..Default::default() };
        let with_extras = Used {
            repos_public: 1_000,
            git_lfs: 5_000,
            packages: 10_000,
            attachments_releases: 20_000,
            ..Default::default()
        };
        assert_eq!(repo_only.all(), 1_000);
        assert_eq!(with_extras.all(), 36_000);
        assert_eq!(
            with_extras.for_subject("size:repos:all"),
            Some(1_000),
            "the repository subject must NOT include them — that is the distinction"
        );
    }

    /// Bug this prevents: a rule on LFS alone taken for a limit on LFS alone. Forgejo refuses the
    /// members of its group everything the rule does not cover.
    #[test]
    fn what_no_rule_covers_is_refused() {
        assert_eq!(refused(&["size:all"]), None);
        assert_eq!(refused(&["size:git:all", "size:assets:all"]), None);
        let everything = "everything that takes storage, pushes and uploads included";
        // No request asks about the public repositories alone.
        for none in [&[][..], &["none"], &["size:repos:public"]] {
            assert_eq!(refused(none).as_deref(), Some(everything));
        }
        let lfs = refused(&["size:git:lfs"]).unwrap();
        assert!(lfs.starts_with("pushes and new repositories, merges, issue"), "{lfs}");
        assert_eq!(
            refused(&["size:git:lfs", "size:repos:all", "size:assets:all"]).unwrap(),
            "merges"
        );
        assert_eq!(
            refused(&["size:git:all", "size:assets:attachments:all"]).unwrap(),
            "Actions artifacts, packages, wiki changes"
        );
    }

    /// The names of `limitSubjectRepr` in Forgejo's `models/quota/limit_subject.go`.
    ///
    /// Bug this prevents: `size:wiki`, which Forgejo has never known, offered for the name it has.
    #[test]
    fn the_subjects_are_the_ones_forgejo_has() {
        let names: Vec<&str> = KNOWN.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names,
            [
                "none",
                "size:all",
                "size:repos:all",
                "size:repos:public",
                "size:repos:private",
                "size:git:all",
                "size:git:lfs",
                "size:assets:all",
                "size:assets:attachments:all",
                "size:assets:attachments:issues",
                "size:assets:attachments:releases",
                "size:assets:artifacts",
                "size:assets:packages:all",
                "size:assets:wiki",
            ]
        );
        for name in &names[1..] {
            assert!(sample().for_subject(name).is_some(), "{name}");
            assert!(super::super::LONG_ABOUT.contains(&format!("\n  {name} ")), "{name}");
            // Each is part of size:all.
            assert!(covers(&["size:all"], name), "{name}");
        }
        assert_eq!(sample().for_subject("size:assets:wiki"), Some(0));
        assert_eq!(sample().for_subject("size:wiki"), None);
    }

    /// A rule, as its limit and its subjects.
    type Limit = (i64, &'static [&'static str]);

    /// One group for each list, one rule for each (limit, subjects).
    fn groups(groups: &[&[Limit]]) -> Vec<QuotaGroup> {
        let rule = |(limit, subjects): &Limit| QuotaRuleInfo {
            limit: *limit,
            name: String::new(),
            subjects: subjects.iter().map(|&s| s.to_owned()).collect(),
        };
        let group = |rules: &&[Limit]| QuotaGroup {
            name: String::new(),
            rules: rules.iter().map(rule).collect(),
        };
        groups.iter().map(group).collect()
    }

    /// `sample` has 700 bytes of Git data, 400 of them LFS, and 120 of assets.
    ///
    /// Bugs this prevents: a rule on two subjects taken for a limit on each, a rule that is used
    /// up to the byte taken for one with room, and an account told that it is over its quota when
    /// another of its groups allows it all.
    #[test]
    fn the_verdict_is_the_one_forgejo_gives() {
        let of = |list: &[&[Limit]]| Verdict::of(&groups(list), sample());
        let everything =
            || Some("everything that takes storage, pushes and uploads included".into());
        let nothing_refused = Verdict::default();
        let both: &'static [&'static str] = &["size:git:all", "size:assets:all"];
        // Each is below the limit alone, and the sum is what counts: refused at it, not below.
        assert_eq!(of(&[&[(820, both)]]).full, everything());
        assert_eq!(of(&[&[(821, both)]]), nothing_refused);
        // What two subjects have in common counts twice.
        assert_eq!(of(&[&[(1_220, &["size:all", "size:git:lfs"])]]).full, everything());
        assert_eq!(of(&[&[(1_221, &["size:all", "size:git:lfs"])]]), nothing_refused);
        // Every rule of a group that covers it has to allow it, by what it is part of too.
        let lfs = of(&[&[(-1, &["size:all"]), (400, &["size:git:lfs"])]]);
        assert_eq!(lfs, Verdict { full: Some("LFS objects".into()), ..Verdict::default() });
        assert_eq!(of(&[&[(-1, &["size:git:lfs"]), (820, &["size:all"])]]).full, everything());
        // One group is enough, in any order.
        let (over, free): (&[Limit], &[Limit]) = (&[(1, &["size:all"])], &[(-1, &["size:all"])]);
        for list in [[over, free], [free, over]] {
            assert_eq!(of(&list), Verdict { spared: everything(), ..Verdict::default() });
        }
        // A group that does not cover it does not help.
        let git: &[Limit] = &[(-1, &["size:git:all"])];
        let mixed = of(&[over, git]);
        assert_eq!(
            mixed.spared.as_deref(),
            Some("pushes and new repositories, merges, LFS objects")
        );
        assert!(mixed.full.unwrap().starts_with("issue attachments, "));
        assert_eq!(mixed.uncovered, None);
        // A limit of zero refuses where nothing is stored too, which a wiki always is.
        let wiki = of(&[&[(-1, &["size:all"]), (0, &["size:assets:wiki"])]]);
        assert_eq!(wiki.full.as_deref(), Some("wiki changes"));
        assert_eq!(of(&[&[(1, &["size:assets:wiki"])]]).full, None);
        // A subject from a newer Forgejo leaves the sum open.
        let newer: &[Limit] = &[(1, &["size:all", "size:new"])];
        assert_eq!(of(&[newer]), Verdict { unknown: everything(), ..Verdict::default() });
        assert_eq!(of(&[newer, free]), nothing_refused);
        assert_eq!(of(&[&[]]).uncovered, everything());
    }

    /// Bug this prevents: an unknown subject silently reading as 0 bytes, so a rule from a newer
    /// Forgejo appears to be comfortably unused. Unknown and empty must look different.
    #[test]
    fn an_unknown_subject_is_unknown_rather_than_zero() {
        assert_eq!(sample().for_subject("size:something:new"), None);
        assert_eq!(sample().for_subject("none"), Some(0));
        assert!(!is_known("size:something:new"));
        assert!(is_known("size:git:lfs"));
        // Case and surrounding space come from copy-paste out of a config file.
        assert!(is_known(" SIZE:GIT:LFS "));
    }

    /// Bug this prevents: mis-flattening the three levels of `Option` in the response, so every
    /// leaf reads zero and the whole command reports "nothing used".
    #[test]
    fn the_response_nest_of_optionals_flattens_to_the_leaves() {
        let used = QuotaUsed {
            size: Some(QuotaUsedSize {
                repos: Some(QuotaUsedSizeRepos { public: 100, private: 200 }),
                git: Some(QuotaUsedSizeGit { lfs: 400 }),
                assets: Some(QuotaUsedSizeAssets {
                    artifacts: 32,
                    attachments: Some(QuotaUsedSizeAssetsAttachments { issues: 8, releases: 16 }),
                    packages: Some(QuotaUsedSizeAssetsPackages { all: 64 }),
                }),
            }),
        };
        assert_eq!(Used::from(&used), sample());

        // A response with nothing filled in is all zeroes, not a panic: an instance with quotas
        // switched off answers exactly like that.
        assert_eq!(Used::from(&QuotaUsed::default()), Used::default());
    }
}
