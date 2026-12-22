//! A path pattern, as `--path` and `--exclude` take it.

use std::fmt;
use std::str::FromStr;

use super::Refusal;
use crate::cmd::support::glob::{self, Glob};

/// A file path pattern, in one of three shapes, told apart by how it is written:
///
/// * a **name** (`src/main.rs`, `docs`) matches that path, and everything under it when it is a
///   directory, as a git pathspec does;
/// * a **directory** (`docs/`, with the trailing slash) matches only what is under it;
/// * a **glob** (anything with `* ? [ {`) matches the whole path, `*` stopping at `/` and `**`
///   crossing it (`src/**/mod.rs`); a glob with no `/` in it matches the file name at any
///   depth, as `.gitignore` reads one, so `*.rs` is every Rust file, and a leading `/` (or
///   `./`) anchors it to the root instead, as in `.gitignore`: `/*.rs` is the root's only. A glob that matches a
///   directory matches everything under it, as a name does (`packages/*` is every file in every
///   package); with a trailing slash (`packages/*/`, or on one brace alternative as in
///   `{docs/,src/}`) it matches only directories.
///
/// A glob is read as `.gitignore` reads one even where its parts look like names: each brace
/// alternative with no `/` but a trailing one (`{docs/,src/}`, like `build*/`) is a directory
/// name at any depth, while `docs/` on its own, which is no glob, is the root's `docs` only, as
/// a git pathspec reads it. Anchor a glob with a leading `/` (`/{docs/,src/}`) for the root's.
///
/// The root on its own (`/`, `./` or `.`) matches the whole tree.
#[derive(Debug, Clone)]
pub struct PathGlob {
    raw: String,
    shape: Shape,
}

#[derive(Debug, Clone)]
enum Shape {
    Name(String),
    Dir(String),
    /// `literal` is the pattern as written, which also matches as a name: a path such as
    /// `app/[id]/page.tsx` contains glob characters and is still somebody's file.
    Glob {
        /// Each brace alternative, with its own shape: `{docs/*.md,*.rs}` is a path from the
        /// root and a file name at any depth.
        alternatives: Vec<Alternative>,
        literal: String,
        /// Written with a trailing `/`: only a directory, never the path itself, matches.
        dir_only: bool,
    },
}

/// One brace alternative of a [`Shape::Glob`].
#[derive(Debug, Clone)]
struct Alternative {
    glob: Glob,
    /// It has no `/`, so it matches a file name at any depth, as `.gitignore` reads one.
    file_name_only: bool,
    literal: String,
    /// Written with a trailing `/` (`{docs/,src/}`), or the whole pattern was: only a directory,
    /// never the path itself, matches.
    dir_only: bool,
}

impl Alternative {
    /// Whether `candidate` (a path, or a directory above one) matches.
    fn matches(&self, candidate: &str) -> bool {
        let subject = if self.file_name_only {
            candidate.rsplit('/').next().unwrap_or(candidate)
        } else {
            candidate
        };
        (self.file_name_only && subject == self.literal) || self.glob.matches(subject)
    }
}

impl PathGlob {
    /// Whether `path` (repository-relative, `/`-separated) matches.
    pub fn matches(&self, path: &str) -> bool {
        match &self.shape {
            Shape::Name(name) => named(path, name),
            Shape::Dir(dir) => path.starts_with(dir.as_str()),
            Shape::Glob { alternatives, literal, dir_only } => {
                // As a name too; written as a directory, only what is under it, never the path.
                let under = path.strip_prefix(literal.as_str()).is_some_and(|r| r.starts_with('/'));
                if under || (!*dir_only && path == literal) {
                    return true;
                }
                // The directories above `path`, then `path` itself for the alternatives that are
                // not directories only: a glob matching any of them matches `path`.
                let mut dirs = path.match_indices('/').map(|(i, _)| &path[..i]);
                dirs.any(|dir| alternatives.iter().any(|a| a.matches(dir)))
                    || (!*dir_only && alternatives.iter().any(|a| !a.dir_only && a.matches(path)))
            }
        }
    }
}

/// `path` is `name`, or under the directory `name`.
fn named(path: &str, name: &str) -> bool {
    path == name || path.strip_prefix(name).is_some_and(|rest| rest.starts_with('/'))
}

impl FromStr for PathGlob {
    type Err = Refusal;

    fn from_str(raw: &str) -> Result<Self, Refusal> {
        // A leading `./` or `/` names the repository root, which every path is relative to; on a
        // glob it anchors it there, as `.gitignore` reads one (`/*.rs` is a root file only).
        let trimmed = raw.trim_start_matches("./");
        let anchored = trimmed.starts_with('/') || trimmed.len() < raw.len();
        let pattern = trimmed.trim_start_matches('/');
        if raw.is_empty() {
            return Err(Refusal::new(
                "the path pattern is empty; pass a file, a directory/ or a glob such as '*.rs'",
            ));
        }
        let shape = if pattern.is_empty() || pattern == "." {
            // The root on its own (`/`, `./`, `.`) is the directory everything is under.
            Shape::Dir(String::new())
        } else if glob::is_glob(pattern) {
            // As a name, `app/[id]/` is the directory `app/[id]`; as a glob, `packages/*/` is
            // `packages/*` matched against directories only.
            let bare = pattern.trim_end_matches('/');
            let refused = |why: String| Refusal::new(format!("{raw:?} is not a glob: {why}"));
            let alternatives = glob::expand(bare)
                .map_err(refused)?
                .into_iter()
                .map(|alt| {
                    // An alternative's own trailing `/` makes it a directory, as one on the whole
                    // pattern does.
                    let dir_only = alt.ends_with('/');
                    let alt = alt.trim_end_matches('/').to_owned();
                    let glob = Glob::new(&alt).map_err(refused)?;
                    let file_name_only = !anchored && !alt.contains('/');
                    Ok(Alternative { glob, file_name_only, literal: alt, dir_only })
                })
                .collect::<Result<Vec<_>, Refusal>>()?;
            Shape::Glob {
                alternatives,
                literal: bare.to_owned(),
                dir_only: bare.len() < pattern.len(),
            }
        } else if pattern.ends_with('/') {
            Shape::Dir(pattern.to_owned())
        } else {
            Shape::Name(pattern.to_owned())
        };
        Ok(Self { raw: raw.to_owned(), shape })
    }
}

impl fmt::Display for PathGlob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn glob(s: &str) -> PathGlob {
        s.parse().unwrap_or_else(|e| panic!("{s}: {e:?}"))
    }

    #[test]
    fn a_name_matches_the_file_and_what_is_under_it() {
        assert!(glob("a.rs").matches("a.rs"));
        assert!(!glob("a.rs").matches("src/a.rs"), "a name is a path from the root");
        assert!(glob("docs").matches("docs/x.md"));
        assert!(!glob("doc").matches("docs/x.md"), "a prefix of a name is not the name");
        assert!(glob("./src/main.rs").matches("src/main.rs"));
    }

    /// Bug this prevents: `{docs/*.md,*.rs}` judged as a whole to contain a `/`, so its `*.rs`
    /// alternative matched only at the root and missed `src/main.rs`. Each alternative is read
    /// on its own: one with no `/` matches the file name at any depth.
    #[test]
    fn each_brace_alternative_has_its_own_shape() {
        let g = glob("{docs/*.md,*.rs}");
        assert!(g.matches("src/main.rs"));
        assert!(g.matches("docs/a.md"));
        assert!(!g.matches("src/a.md"), "docs/*.md is a path from the root");
    }

    #[test]
    fn a_trailing_slash_is_a_directory() {
        assert!(glob("docs/").matches("docs/a/b.md"));
        assert!(!glob("docs/").matches("docs"));
    }

    #[test]
    fn a_glob_without_a_slash_matches_the_file_name_and_with_one_the_path() {
        assert!(glob("*.rs").matches("a.rs"));
        assert!(glob("*.rs").matches("src/deep/a.rs"));
        assert!(!glob("src/*.rs").matches("src/deep/a.rs"), "* stops at /");
        assert!(glob("src/**/mod.rs").matches("src/a/b/mod.rs"));
        assert!(glob("{a,b}.txt").matches("dir/b.txt"));
    }

    /// Bug this prevents: `packages/*/` matching nothing, since no path ends in `/`.
    #[test]
    fn a_glob_matching_a_directory_matches_what_is_under_it() {
        assert!(glob("packages/*/").matches("packages/a/src/x.rs"));
        assert!(!glob("packages/*/").matches("packages/README.md"), "a file is no directory");
        assert!(glob("packages/*").matches("packages/a/src/x.rs"));
        assert!(glob("packages/*").matches("packages/README.md"));
        assert!(glob("build*/").matches("src/build-out/x.o"), "a name glob at any depth");
        assert!(!glob("build*/").matches("src/build.rs"));
        assert!(!glob("src/*.rs").matches("lib/src/a.rs"), "a path glob is from the root");
    }

    /// Bug this prevents: `{docs/,src/}` matching nothing, its alternatives keeping their
    /// trailing `/`, which no path ends in. Each alternative written with one is the directory
    /// form, as `docs/` alone is: only what is under it matches.
    #[test]
    fn a_brace_alternative_with_a_trailing_slash_is_a_directory() {
        let g = glob("{docs/,src/}");
        assert!(g.matches("docs/a.md"));
        assert!(g.matches("src/deep/x.rs"));
        assert!(!g.matches("docs"), "a file named docs is no directory");
        assert!(!g.matches("README.md"));
        // One alternative a directory, the other not.
        // A glob, so read as `.gitignore` reads one: a directory name at any depth, unlike
        // `docs/` on its own; anchored with a leading `/`.
        assert!(g.matches("site/docs/a.md"));
        assert!(!glob("docs/").matches("site/docs/a.md"));
        assert!(!glob("/{docs/,src/}").matches("site/docs/a.md"));
        assert!(glob("/{docs/,src/}").matches("docs/a.md"));
        let mixed = glob("{target/,*.lock}");
        assert!(mixed.matches("target/debug/x"));
        assert!(mixed.matches("Cargo.lock"));
        assert!(!mixed.matches("target"), "target/ is a directory only");
    }

    /// Bug this prevents: `/*.rs` matching a Rust file at any depth, its leading `/` dropped,
    /// though `.gitignore` reads a leading `/` as "from the root". It anchors the glob there.
    #[test]
    fn a_leading_slash_anchors_a_glob_to_the_root() {
        assert!(glob("/*.rs").matches("main.rs"));
        assert!(!glob("/*.rs").matches("src/main.rs"), "anchored to the root");
        assert!(glob("*.rs").matches("src/main.rs"), "unanchored, any depth");
        assert!(!glob("/build*/").matches("src/build-out/x.o"));
        assert!(glob("/build*/").matches("build-out/x.o"));
        assert!(glob("/{a,b}.txt").matches("b.txt") && !glob("/{a,b}.txt").matches("d/b.txt"));
    }

    #[test]
    fn empty_and_broken_patterns_are_refused() {
        assert!("".parse::<PathGlob>().is_err());
        assert!("[a".parse::<PathGlob>().is_err());
    }

    /// Bug this prevents: `/` or `./` (the repository root, as a leading one reads) refused as
    /// an empty pattern. On its own it names the root, so it matches the whole tree.
    #[test]
    fn the_root_on_its_own_matches_the_whole_tree() {
        for root in ["/", "./", ".", "//"] {
            let g = glob(root);
            assert!(g.matches("a.rs") && g.matches("src/deep/a.rs"), "{root}");
            assert_eq!(g.to_string(), root);
        }
    }

    /// A path with glob characters in its name (Next.js routes) still matches itself, and
    /// everything under it, as well as what the glob reads.
    #[test]
    fn a_glob_also_matches_literally() {
        let route: PathGlob = "app/[id]/page.tsx".parse().unwrap();
        assert!(route.matches("app/[id]/page.tsx"));
        assert!(route.matches("app/i/page.tsx"), "the class still reads as one");
        assert!(!route.matches("app/x/page.tsx"));
        let dir: PathGlob = "app/[id]".parse().unwrap();
        assert!(dir.matches("app/[id]/page.tsx"));
        let dir: PathGlob = "app/[id]/".parse().unwrap();
        assert!(dir.matches("app/[id]/page.tsx"), "the directory form, trailing slash and all");
        // Bug this prevents: the directory form matching a *file* at the literal path, as a name
        // does. With the trailing slash only what is under it matches.
        assert!(!dir.matches("app/[id]"), "a file named app/[id] is no directory");
        let file: PathGlob = "[slug].tsx".parse().unwrap();
        assert!(file.matches("pages/blog/[slug].tsx"), "a file name at any depth");
        assert!(file.matches("pages/s.tsx"), "and still the glob");
    }
}
