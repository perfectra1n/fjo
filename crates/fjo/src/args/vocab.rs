//! Value sets the server documents in prose but the specification does not enumerate.
//!
//! Each is an open enum, like the generated ones: the known values are offered to completion,
//! and anything else still reaches the server verbatim, because the flags these back have
//! always accepted any string and a newer instance may accept a value listed nowhere here. Parse
//! them with [`super::open_enum()`].

forgejo_model::open_enum! {
    /// A package registry type, as `GET /packages/{owner}?type=` takes it: the types Forgejo
    /// implements today. `container` is the one most often mistyped, as `docker`.
    pub enum PackageType {
        "alpine" => Alpine,
        "alt" => Alt,
        "arch" => Arch,
        "cargo" => Cargo,
        "chef" => Chef,
        "composer" => Composer,
        "conan" => Conan,
        "conda" => Conda,
        "container" => Container,
        "cran" => Cran,
        "debian" => Debian,
        "generic" => Generic,
        "go" => Go,
        "helm" => Helm,
        "maven" => Maven,
        "npm" => Npm,
        "nuget" => Nuget,
        "pub" => Pub,
        "pypi" => Pypi,
        "rpm" => Rpm,
        "rubygems" => Rubygems,
        "swift" => Swift,
        "vagrant" => Vagrant,
    }
    default = Generic;
}

forgejo_model::open_enum! {
    /// How `GET /repos/{owner}/{repo}/pulls` orders pull requests. Given none, Forgejo orders
    /// newest first by creation, which no value names; the `default` below only fills the
    /// macro's slot and is never sent.
    pub enum PrSort {
        "oldest" => Oldest,
        "recentupdate" => RecentUpdate,
        "recentclose" => RecentClose,
        "leastupdate" => LeastUpdate,
        "mostcomment" => MostComment,
        "leastcomment" => LeastComment,
        "priority" => Priority,
    }
    default = RecentUpdate;
}

forgejo_model::open_enum! {
    /// How `GET /repos/search` orders repositories.
    pub enum RepoSort {
        "alpha" => Alpha,
        "created" => Created,
        "updated" => Updated,
        "size" => Size,
        "git_size" => GitSize,
        "lfs_size" => LfsSize,
        "stars" => Stars,
        "forks" => Forks,
        "id" => Id,
    }
    default = Alpha;
}

forgejo_model::open_enum! {
    /// How `GET /admin/users` orders accounts.
    pub enum UserSort {
        "oldest" => Oldest,
        "newest" => Newest,
        "alphabetically" => Alphabetically,
        "reversealphabetically" => ReverseAlphabetically,
        "recentupdate" => RecentUpdate,
        "leastupdate" => LeastUpdate,
    }
    default = Alphabetically;
}

forgejo_model::open_enum! {
    /// How a webhook encodes its payload.
    pub enum HookContentType {
        "json" => Json,
        "form" => Form,
    }
    default = Json;
}

forgejo_model::open_enum! {
    /// Why a conversation is locked, as `issue lock -r` and `pr lock -r` take it: the four
    /// reasons Forgejo offers by default, spelled as flags are. Forgejo stores the reason as free
    /// text and does not check it, so anything else is sent as typed.
    pub enum LockReason {
        "too-heated" => TooHeated,
        "off-topic" => OffTopic,
        "resolved" => Resolved,
        "spam" => Spam,
    }
    default = Resolved;
}

impl LockReason {
    /// The reason as Forgejo's web UI writes it (`Too heated`), or the text as typed.
    pub fn as_forgejo(&self) -> &str {
        match self {
            Self::TooHeated => "Too heated",
            Self::OffTopic => "Off-topic",
            Self::Resolved => "Resolved",
            Self::Spam => "Spam",
            Self::Unknown(text) => text,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The flag spellings become the strings Forgejo's own UI stores; anything else is kept.
    #[test]
    fn lock_reasons_are_sent_in_forgejos_words() {
        assert_eq!(LockReason::from("too-heated").as_forgejo(), "Too heated");
        assert_eq!(LockReason::from("off-topic").as_forgejo(), "Off-topic");
        assert_eq!(LockReason::from("resolved").as_forgejo(), "Resolved");
        assert_eq!(LockReason::from("spam").as_forgejo(), "Spam");
        assert_eq!(LockReason::from("bikeshedding").as_forgejo(), "bikeshedding");
    }

    /// `container` is the registry type; `docker` is what people type. Sorted, so a list of
    /// them reads predictably.
    #[test]
    fn the_package_types_are_sorted_and_name_container() {
        assert!(PackageType::KNOWN.contains(&"container"));
        assert!(!PackageType::KNOWN.contains(&"docker"));
        let mut sorted = PackageType::KNOWN.to_vec();
        sorted.sort_unstable();
        assert_eq!(sorted, PackageType::KNOWN);
    }

    /// An unknown value survives verbatim, so it reaches the server exactly as typed.
    #[test]
    fn an_unknown_value_round_trips() {
        assert_eq!(PackageType::from("Cargo").as_str(), "Cargo");
        assert_eq!(UserSort::from("lastlogin").as_str(), "lastlogin");
        assert_eq!(RepoSort::from("stars"), RepoSort::Stars);
    }
}
