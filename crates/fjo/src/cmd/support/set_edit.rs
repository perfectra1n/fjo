//! The `--add-X` / `--remove-X` pair every `edit` command takes.
//!
//! An edit mutates a set rather than replacing it, so that it cannot discard a value somebody
//! else added between the read and the write (`docs/porcelain-conventions.md`, "Flags with fixed
//! meanings"). Every command with such a pair goes through [`SetEdit`]:
//!
//! - [`SetEdit::validate`] refuses a value named in both lists, before any request. "Add `bug`
//!   and remove `bug`" has no answer a script could rely on, so it is a usage error rather than
//!   a precedence rule.
//! - [`SetEdit::apply`] computes the new set from the current one, for the commands whose API
//!   only offers "replace the whole list".
//! - Labels are the exception, since a label is named by name and attached by id: they go
//!   through [`super::resolve::plan_label_change`], which keeps the attached labels by id and works
//!   out both the per-label writes (`fjo issue edit`) and the replacement set (`fjo pr edit`).

use std::fmt;

use forgejo_core::error::Result;

use super::usage;

/// How two values of a set are compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compare {
    /// Ignoring case, as Forgejo compares logins and label names: `--remove-assignee Alice`
    /// removes `alice`. The one rule [`super::resolve::same_name_ci`] states, which
    /// [`super::resolve::pick`] matches names by too.
    IgnoreCase,
    /// Byte-for-byte, for values the server matches exactly (webhook event names).
    Exact,
}

impl Compare {
    /// Whether `a` and `b` are one value under this comparison.
    pub fn same(self, a: &str, b: &str) -> bool {
        match self {
            Compare::IgnoreCase => super::resolve::same_name_ci(a, b),
            Compare::Exact => a == b,
        }
    }
}

/// The `--add-X` / `--remove-X` pair of one edit command, as given on the command line.
///
/// `T` is the flags' value type: a `String`, or a typed value such as
/// [`crate::args::UserArg`] that compares by its text as typed.
#[derive(Debug)]
pub struct SetEdit<'a, T = String> {
    /// The `--add-X` values, in the order given.
    pub add: &'a [T],
    /// The `--remove-X` values, in the order given.
    pub remove: &'a [T],
}

impl<T> Clone for SetEdit<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for SetEdit<'_, T> {}

impl<'a, T: AsRef<str> + fmt::Display> SetEdit<'a, T> {
    /// The pair, not yet validated.
    pub fn new(add: &'a [T], remove: &'a [T]) -> Self {
        Self { add, remove }
    }

    /// Neither flag was given, so the set is left alone (and need not be read).
    pub fn is_empty(&self) -> bool {
        self.add.is_empty() && self.remove.is_empty()
    }

    /// A usage error when one value is named by both `--add-{flag}` and `--remove-{flag}`.
    ///
    /// `flag` is the noun after `--add-`, such as `label`. Call it before any request, so a
    /// contradictory command line costs nothing and changes nothing.
    pub fn validate(&self, flag: &str, cmp: Compare) -> Result<()> {
        self.validate_flags(&format!("--add-{flag}"), &format!("--remove-{flag}"), cmp)
    }

    /// [`SetEdit::validate`], for a pair not spelled `--add-X`/`--remove-X`
    /// (`--allow-merge-style`/`--disallow-merge-style`, `--copy`/`--no-copy`): `add` and `remove`
    /// are the two flags in full.
    pub fn validate_flags(&self, add: &str, remove: &str, cmp: Compare) -> Result<()> {
        let clash = self.add.iter().find_map(|a| {
            self.remove.iter().find(|r| cmp.same(a.as_ref(), r.as_ref())).map(|r| (a, r))
        });
        match clash {
            None => Ok(()),
            Some((added, removed)) => {
                Err(usage(format!("`{add} {added}` and `{remove} {removed}` cancel out; pass one")))
            }
        }
    }
}

impl<T: Clone + AsRef<str>> SetEdit<'_, T> {
    /// The edited set: `current` minus the removals, then each addition not already present.
    ///
    /// Order-preserving, so an edit does not reshuffle a list for no reason, and idempotent:
    /// adding what is already there does not duplicate it.
    pub fn apply(&self, current: Vec<T>, cmp: Compare) -> Vec<T> {
        let mut out = current;
        out.retain(|existing| !self.remove.iter().any(|r| cmp.same(r.as_ref(), existing.as_ref())));
        for value in self.add {
            if !out.iter().any(|existing| cmp.same(existing.as_ref(), value.as_ref())) {
                out.push(value.clone());
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::resolve::Matching;

    fn owned(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| (*v).to_owned()).collect()
    }

    /// Bug this prevents: replace-semantics on an edit. `--add-label bug` must not discard the
    /// `needs-review` label a colleague added thirty seconds ago.
    #[test]
    fn add_and_remove_mutate_the_existing_set() {
        let current = owned(&["needs-review", "bug"]);
        let apply = |add: &[&str], remove: &[&str]| {
            let (add, remove) = (owned(add), owned(remove));
            SetEdit::new(&add, &remove).apply(current.clone(), Compare::IgnoreCase)
        };
        assert_eq!(apply(&["docs"], &[]), ["needs-review", "bug", "docs"]);
        assert_eq!(apply(&[], &["bug"]), ["needs-review"]);
        // Case-insensitive, as Forgejo compares them.
        assert_eq!(apply(&[], &["BUG"]), ["needs-review"]);
        // Idempotent: adding what is already there must not duplicate it.
        assert_eq!(apply(&["bug"], &[]), ["needs-review", "bug"]);
    }

    /// Webhook event names are matched exactly by the server, so `Push` is not `push`.
    #[test]
    fn exact_comparison_distinguishes_case() {
        let (add, remove) = (owned(&["Push", "release", "release"]), owned(&["ISSUES"]));
        let edit = SetEdit::new(&add, &remove);
        assert_eq!(
            edit.apply(owned(&["push", "issues"]), Compare::Exact),
            ["push", "issues", "Push", "release"]
        );
    }

    /// Bug this prevents: `--add-label bug --remove-label bug` meaning "add" on `pr edit` and
    /// "remove" on `issue edit`. It means neither, and says so.
    #[test]
    fn the_same_value_in_both_lists_is_a_usage_error_naming_the_pair() {
        let (add, remove) = (owned(&["docs", "bug"]), owned(&["BUG"]));
        let err = SetEdit::new(&add, &remove).validate("label", Compare::IgnoreCase).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(
            err.to_string().contains("`--add-label bug` and `--remove-label BUG` cancel out"),
            "{err}"
        );

        // Under exact comparison those are two different values.
        assert!(SetEdit::new(&add, &remove).validate("label", Compare::Exact).is_ok());
        let (add, remove) = (owned(&["push"]), owned(&["push"]));
        assert!(SetEdit::new(&add, &remove).validate("event", Compare::Exact).is_err());
    }

    /// Bug this prevents: `--add-label Ärger --remove-label ärger` let through as two labels,
    /// while the lookup that resolved them called them one, because the pair compared ASCII
    /// case only and the lookup Unicode case.
    #[test]
    fn ignoring_case_is_the_lookups_rule_beyond_ascii() {
        assert!(Compare::IgnoreCase.same("Ärger", "ärger"));
        assert!(!Compare::Exact.same("Ärger", "ärger"));
        let (add, remove) = (owned(&["Ärger"]), owned(&["ärger"]));
        let err = SetEdit::new(&add, &remove).validate("label", Compare::IgnoreCase).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        let applied =
            SetEdit::new(&[], &remove).apply(owned(&["Ärger", "bug"]), Compare::IgnoreCase);
        assert_eq!(applied, ["bug"]);
        // And the lookup agrees with the pair, both ways round.
        for (typed, have) in [("ärger", "Ärger"), ("Ärger", "ärger"), ("ÄRGER", "ärger")] {
            let items = [have];
            let hit = super::super::resolve::pick(&items, typed, |s| s, Matching::IgnoreCase);
            assert_eq!(hit.ok().copied(), Some(have), "{typed}");
            assert!(Compare::IgnoreCase.same(typed, have), "{typed}");
        }
    }

    #[test]
    fn empty_means_neither_flag() {
        let some = owned(&["x"]);
        assert!(SetEdit::<String>::new(&[], &[]).is_empty());
        assert!(!SetEdit::new(&some, &[]).is_empty());
        assert!(!SetEdit::new(&[], &some).is_empty());
    }
}
