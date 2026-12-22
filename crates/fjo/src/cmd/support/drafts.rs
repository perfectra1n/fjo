//! What `--recover` reads back: the text of a create that failed, and the repository it was for.
//!
//! The text of an issue in a private repository must not be posted to a public one because
//! `--recover` was run from another checkout, so a draft says where it was going and is refused
//! anywhere else. It is written through [`write_private`], readable by its owner only.

use std::path::{Path, PathBuf};

use forgejo_core::config::HostKey;
use forgejo_core::error::Result;
use forgejo_core::types::RepoSlug;
use serde::{Deserialize, Serialize};

use super::fs::{Target, write_private};
use super::usage;

#[derive(Serialize, Deserialize)]
struct Saved<D> {
    /// `host/owner/name`. A draft written before this was recorded has none, and is taken as is:
    /// `issue create --recover` names the file, so whoever runs it chose that one. `pr create
    /// --recover` finds its own, and never reads one that old.
    #[serde(default)]
    repository: Option<String>,
    #[serde(flatten)]
    draft: D,
}

/// How a draft names `slug` on `host`.
fn repository(host: &HostKey, slug: &RepoSlug) -> String {
    format!("{host}/{slug}")
}

/// Save `draft`, for `slug` on `host`, returning where.
///
/// Best effort: a failure to save is reported by *not* mentioning a path, never by replacing the
/// server's error with a filesystem one.
pub fn save(
    target: Target<'_>,
    host: &HostKey,
    slug: &RepoSlug,
    draft: &impl Serialize,
) -> Option<PathBuf> {
    let saved = Saved { repository: Some(repository(host, slug)), draft };
    write_private(target, &serde_json::to_vec_pretty(&saved).ok()?).ok()
}

/// The draft at `path`, which has to have been written for `slug` on `host`.
pub fn load<D: for<'de> Deserialize<'de>>(
    path: &Path,
    host: &HostKey,
    slug: &RepoSlug,
) -> Result<D> {
    let shown = path.display();
    let text =
        std::fs::read_to_string(path).map_err(|e| usage(format!("--recover {shown}: {e}")))?;
    let saved: Saved<D> = serde_json::from_str(&text)
        .map_err(|e| usage(format!("--recover {shown}: not a draft fjo wrote ({e})")))?;
    let here = repository(host, slug);
    match saved.repository {
        // Forgejo's names are case-insensitive.
        Some(there) if !there.eq_ignore_ascii_case(&here) => Err(usage(format!(
            "--recover {shown}: that draft was written for {there}, not {here}; run the command \
             for {there} to use it"
        ))),
        _ => Ok(saved.draft),
    }
}

/// The name of the one draft kept for `slug` on `host`.
///
/// Percent-encoded, so no two repositories share a name (`a-b/c` and `a/b-c` would, with every
/// separator made a dash) and none has a character a file name cannot hold.
pub fn file_name(prefix: &str, host: &HostKey, slug: &RepoSlug) -> String {
    let repository = repository(host, slug).to_ascii_lowercase();
    format!("{prefix}-{}.json", forgejo_core::http::encode::query(&repository))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(h: &str) -> HostKey {
        HostKey::parse(h).unwrap()
    }

    /// Bug this prevents: a private issue's text posted to another repository, because
    /// `--recover` was run in another checkout, or against another instance.
    #[test]
    fn a_draft_is_refused_outside_the_repository_it_was_written_for() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d.json");
        let (h, slug) = (host("forge.test"), RepoSlug::new("o", "r"));
        let text = std::collections::BTreeMap::from([("title".to_owned(), "secret".to_owned())]);
        save(Target::Replace(&path), &h, &slug, &text).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }

        type Text = std::collections::BTreeMap<String, String>;
        assert_eq!(load::<Text>(&path, &h, &slug).unwrap(), text);
        assert_eq!(load::<Text>(&path, &h, &RepoSlug::new("O", "R")).unwrap(), text);
        for (h, slug) in [
            (host("forge.test"), RepoSlug::new("o", "public")),
            (host("other.test"), RepoSlug::new("o", "r")),
        ] {
            let e = load::<Text>(&path, &h, &slug).unwrap_err();
            assert_eq!(e.exit_code(), 2);
            assert!(e.to_string().contains("written for forge.test/o/r"), "{e}");
        }

        // One an older fjo wrote does not say.
        std::fs::write(&path, r#"{"title":"secret"}"#).unwrap();
        assert_eq!(load::<Text>(&path, &h, &slug).unwrap(), text);
    }

    /// Bug this prevents: two repositories sharing one draft, the second overwriting the first.
    #[test]
    fn every_repository_has_its_own_file() {
        let name = |h: &str, o: &str, r: &str| file_name("pr", &host(h), &RepoSlug::new(o, r));
        let names = [
            name("forge.test", "a-b", "c"),
            name("forge.test", "a", "b-c"),
            name("other.test", "a", "b-c"),
        ];
        assert_eq!(std::collections::BTreeSet::from(names.clone()).len(), 3, "{names:?}");
        assert_eq!(name("forge.test", "A", "R"), name("forge.test", "a", "r"));
        assert!(!name("[::1]:3000", "a", "r").contains(['/', ':', '[']));
    }
}
