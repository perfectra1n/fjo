//! What to read to learn the state a failed write left behind.
//!
//! A remedy that says "read the current state" or "check whether the request went through"
//! sends a `GET`. For most writes that is a `GET` of the same path: `PATCH repos/o/r/issues/5`
//! is read back with `GET repos/o/r/issues/5`. A *write-only* route is different: the API has
//! nothing to `GET` there (`actions/runs/5/rerun`, `pulls/12/merge`, `admin/users/{u}`,
//! `issues/5/labels/2`), and the state the write changed lives on another resource.
//!
//! [`WRITE_ONLY`] lists those routes explicitly: every route of the Forgejo API specification
//! that takes a write and no `GET`, each with the resource that answers for it, or with nothing
//! where no `GET` in the API reads what it changed. One route with a `GET` is listed too:
//! `pulls/{index}/merge`, whose `GET` says only whether it is merged. A test checks the table against the
//! specification, both ways. Nothing here guesses from the shape of a path: a write the table
//! does not name has a `GET` at its own path, and is read back there.

/// What a remedy reads to learn the state a request left behind.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ReadBack {
    /// `GET` this path, relative to `/api/v1/`, with any query the request carried.
    Path(String),
    /// No `GET` in the API reads what this write changed.
    Unreadable,
}

/// How a write-only route is read back.
#[derive(Clone, Copy)]
enum Read {
    /// The resource this many trailing segments up: `runs/{run}/rerun` → `runs/{run}` is 1.
    Up(usize),
    /// Another route, its placeholders filled from the ones of the same name in the write's:
    /// `admin/users/{username}` → `users/{username}`.
    At(&'static str),
    /// Nothing reads it.
    Nothing,
}

/// Every route of the API that takes a write and no `GET`, as the specification spells it
/// (placeholders in braces), and how its effect is read; and `pulls/{index}/merge`, whose `GET`
/// says less than the pull request does.
const WRITE_ONLY: &[(&str, Read)] = &[
    // Workflow runs: a run's status shows what happened to it and to its jobs.
    ("repos/{owner}/{repo}/actions/runs/{run}/cancel", Read::Up(1)),
    ("repos/{owner}/{repo}/actions/runs/{run}/rerun", Read::Up(1)),
    ("repos/{owner}/{repo}/actions/jobs/{job_id}/rerun", Read::Up(1)),
    // A dispatched workflow is read as the run it started: there is no route for a workflow.
    (
        "repos/{owner}/{repo}/actions/workflows/{workflow_id}/dispatches",
        Read::At("repos/{owner}/{repo}/actions/runs"),
    ),
    // Secrets are listed by name, never read one by one.
    ("orgs/{org}/actions/secrets/{secretname}", Read::Up(1)),
    ("repos/{owner}/{repo}/actions/secrets/{secretname}", Read::Up(1)),
    ("user/actions/secrets/{secretname}", Read::Up(1)),
    // Repositories.
    ("repos/{owner}/{repo}/avatar", Read::Up(1)),
    ("repos/{owner}/{repo}/convert", Read::Up(1)),
    ("repos/{owner}/{repo}/hooks/{id}/tests", Read::Up(1)),
    ("repos/{owner}/{repo}/mirror-sync", Read::Up(1)),
    ("repos/{owner}/{repo}/push_mirrors-sync", Read::Up(1)),
    ("repos/{owner}/{repo}/topics/{topic}", Read::Up(1)),
    ("repos/{owner}/{repo}/transfer", Read::Up(1)),
    ("repos/{owner}/{repo}/transfer/accept", Read::Up(2)),
    ("repos/{owner}/{repo}/transfer/reject", Read::Up(2)),
    // The repository is not what these changed: the branch a patch is committed to and the
    // new repository's name are in the body.
    ("repos/{owner}/{repo}/diffpatch", Read::Nothing),
    ("repos/{template_owner}/{template_repo}/generate", Read::Nothing),
    ("repos/migrate", Read::Nothing),
    ("repos/{owner}/{repo}/wiki/new", Read::At("repos/{owner}/{repo}/wiki/pages")),
    ("org/{org}/repos", Read::At("orgs/{org}/repos")),
    // Issues.
    (
        "repos/{owner}/{repo}/issues/{index}/comments/{id}",
        Read::At("repos/{owner}/{repo}/issues/comments/{id}"),
    ),
    ("repos/{owner}/{repo}/issues/{index}/deadline", Read::Up(1)),
    ("repos/{owner}/{repo}/issues/{index}/labels/{id}", Read::Up(1)),
    ("repos/{owner}/{repo}/issues/{index}/lock", Read::Up(1)),
    ("repos/{owner}/{repo}/issues/{index}/pin", Read::Up(1)),
    ("repos/{owner}/{repo}/issues/{index}/pin/{position}", Read::Up(2)),
    ("repos/{owner}/{repo}/issues/{index}/stopwatch/delete", Read::Up(2)),
    ("repos/{owner}/{repo}/issues/{index}/stopwatch/start", Read::Up(2)),
    ("repos/{owner}/{repo}/issues/{index}/stopwatch/stop", Read::Up(2)),
    ("repos/{owner}/{repo}/issues/{index}/subscriptions/{user}", Read::Up(1)),
    ("repos/{owner}/{repo}/issues/{index}/times/{id}", Read::Up(1)),
    // Pull requests.
    ("repos/{owner}/{repo}/pulls/{index}/merge", Read::Up(1)),
    ("repos/{owner}/{repo}/pulls/{index}/update", Read::Up(1)),
    ("repos/{owner}/{repo}/pulls/{index}/requested_reviewers", Read::Up(1)),
    ("repos/{owner}/{repo}/pulls/{index}/reviews/{id}/dismissals", Read::Up(1)),
    ("repos/{owner}/{repo}/pulls/{index}/reviews/{id}/undismissals", Read::Up(1)),
    ("orgs/{org}/avatar", Read::Up(1)),
    // Renames: the old name answering 404 is the rename having gone through.
    ("orgs/{org}/rename", Read::Up(1)),
    ("admin/users/{username}/rename", Read::At("users/{username}")),
    // Blocking is read on the list of blocked accounts.
    ("orgs/{org}/block/{username}", Read::At("orgs/{org}/list_blocked")),
    ("orgs/{org}/unblock/{username}", Read::At("orgs/{org}/list_blocked")),
    ("user/block/{username}", Read::At("user/list_blocked")),
    ("user/unblock/{username}", Read::At("user/list_blocked")),
    // Users, as an administrator changes them, read as anyone reads them.
    ("admin/users/{username}", Read::At("users/{username}")),
    ("admin/users/{username}/keys", Read::At("users/{username}/keys")),
    ("admin/users/{username}/keys/{id}", Read::At("users/{username}/keys")),
    ("admin/users/{username}/orgs", Read::At("users/{username}/orgs")),
    ("admin/users/{username}/repos", Read::At("users/{username}/repos")),
    ("admin/users/{username}/tokens/{token}", Read::Up(1)),
    ("users/{username}/tokens/{token}", Read::Up(1)),
    ("user/avatar", Read::Up(1)),
    // Administration.
    ("admin/cron/{task}", Read::Up(1)),
    ("admin/unadopted/{owner}/{repo}", Read::Up(2)),
    // Quota: a group shows its rules, its members and what a user's groups come to.
    (
        "admin/quota/groups/{quotagroup}/rules/{quotarule}",
        Read::At("admin/quota/groups/{quotagroup}"),
    ),
    ("admin/quota/groups/{quotagroup}/users/{username}", Read::Up(1)),
    ("admin/users/{username}/quota/groups", Read::Up(1)),
    // Packages and keys.
    ("packages/{owner}/{type}/{name}/-/link/{repo_name}", Read::Nothing),
    ("packages/{owner}/{type}/{name}/-/unlink", Read::Nothing),
    // Verifying a key changes nothing the signed-in user's record shows.
    ("user/gpg_key_verify", Read::Nothing),
    // Federation: what another server made of an activity is not this one's to show.
    ("activitypub/actor/inbox", Read::Nothing),
    ("activitypub/actor/outbox", Read::Nothing),
    ("activitypub/repository-id/{repository-id}/inbox", Read::Nothing),
    ("activitypub/repository-id/{repository-id}/outbox", Read::Nothing),
    ("activitypub/user-id/{user-id}/inbox", Read::Nothing),
    ("user/activitypub/follow", Read::Nothing),
    // Rendering changes nothing: there is no state to read.
    ("markdown", Read::Nothing),
    ("markdown/raw", Read::Nothing),
    ("markup", Read::Nothing),
];

/// What to read after a `method` request to `rel` (relative to `/api/v1/`, query included)
/// failed. A read is read again at its own path; a write is read at its own path unless
/// [`WRITE_ONLY`] names its route, and then without its query, which was the write's.
pub(super) fn read_back(method: Option<&str>, rel: &str) -> ReadBack {
    let reads = matches!(method, None | Some("GET" | "HEAD" | "OPTIONS"));
    if reads {
        return ReadBack::Path(rel.to_owned());
    }
    let path = rel.split_once('?').map_or(rel, |(p, _)| p);
    let segments: Vec<&str> = path.split('/').collect();
    let Some((route, read)) = WRITE_ONLY.iter().find(|(route, _)| matches(route, &segments)) else {
        return ReadBack::Path(rel.to_owned());
    };
    match read {
        Read::Up(n) => ReadBack::Path(segments[..segments.len().saturating_sub(*n)].join("/")),
        Read::At(target) => ReadBack::Path(fill(target, route, &segments)),
        Read::Nothing => ReadBack::Unreadable,
    }
}

/// `target` with each `{placeholder}` replaced by the segment that `route`'s placeholder of
/// the same name matched in `segments`. A placeholder `route` does not have (the table's test
/// rules that out) is left as written.
fn fill(target: &str, route: &str, segments: &[&str]) -> String {
    target
        .split('/')
        .map(|t| {
            route
                .split('/')
                .zip(segments)
                .find_map(|(r, s)| (t.starts_with('{') && r == t).then_some(*s))
                .unwrap_or(t)
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Whether `segments` is an instance of `route`: the same number of segments, each literal
/// equal and each `{placeholder}` a non-empty segment.
fn matches(route: &str, segments: &[&str]) -> bool {
    let pattern: Vec<&str> = route.split('/').collect();
    pattern.len() == segments.len()
        && pattern.iter().zip(segments).all(
            |(p, s)| {
                if p.starts_with('{') { !s.is_empty() } else { p == s }
            },
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::BTreeSet;

    /// `(non-GET routes, GET routes)` of the specification the client is generated from,
    /// relative to `/api/v1/` and with every placeholder spelled `{}`.
    fn spec_routes() -> (BTreeSet<String>, BTreeSet<String>) {
        // Found by its name's shape, so updating the specification cannot leave this behind.
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../spec");
        let path = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .filter_map(|e| Some(e.ok()?.path()))
            .find(|p| {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
                name.starts_with("forgejo-v") && name.ends_with(".json")
            })
            .unwrap_or_default();
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let spec: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        let (mut writes, mut gets) = (BTreeSet::new(), BTreeSet::new());
        for (route, ops) in spec["paths"].as_object().into_iter().flatten() {
            let route = shape(route.trim_start_matches('/'));
            for method in ops.as_object().into_iter().flatten().map(|(m, _)| m.as_str()) {
                match method {
                    "get" => gets.insert(route.clone()),
                    "post" | "put" | "patch" | "delete" => writes.insert(route.clone()),
                    _ => false,
                };
            }
        }
        assert!(!writes.is_empty(), "read the specification at {}", path.display());
        (writes, gets)
    }

    /// A route with every placeholder spelled `{}`, so routes compare by shape.
    fn shape(route: &str) -> String {
        route
            .split('/')
            .map(|s| if s.starts_with('{') { "{}" } else { s })
            .collect::<Vec<_>>()
            .join("/")
    }

    /// Bug this prevents: a write-only route the table misses (`DELETE admin/users/{u}`,
    /// `DELETE …/issues/{i}/labels/{id}`, `PUT …/topics/{t}`), read back with a `GET` of its own
    /// path, which the API answers with 404 or 405; and a table entry that names a route the API
    /// does not have, reads a resource it cannot `GET`, or says nothing reads a route whose
    /// resource can be read. Exhaustive both ways: every route with a write method and no `GET`
    /// is in the table, and nothing else is.
    #[test]
    fn the_table_is_every_write_only_route_of_the_specification() {
        let (writes, gets) = spec_routes();
        let write_only: BTreeSet<String> =
            writes.iter().filter(|r| !gets.contains(*r)).cloned().collect();
        let listed: BTreeSet<String> = WRITE_ONLY.iter().map(|(r, _)| shape(r)).collect();
        assert_eq!(listed.len(), WRITE_ONLY.len(), "a route is listed twice");
        let missing: Vec<&String> = write_only.difference(&listed).collect();
        assert!(missing.is_empty(), "write-only routes the table misses: {missing:#?}");
        // The one route listed though it has a `GET`: that `GET` answers 204 or 404 for merged
        // or not, which the pull request itself shows along with everything else.
        let read_elsewhere = ["repos/{}/{}/pulls/{}/merge".to_owned()];
        let extra: Vec<&String> =
            listed.difference(&write_only).filter(|r| !read_elsewhere.contains(r)).collect();
        assert!(extra.is_empty(), "listed but not write-only in the specification: {extra:#?}");

        for (route, read) in WRITE_ONLY {
            let shaped = shape(route);
            let segments: Vec<&str> = shaped.split('/').collect();
            match read {
                Read::Up(n) => {
                    let parent = segments[..segments.len() - n].join("/");
                    assert!(gets.contains(&parent), "{route}: nothing GETs {parent}");
                }
                Read::At(target) => {
                    assert!(gets.contains(&shape(target)), "{route}: nothing GETs {target}");
                    let names = |r: &'static str| {
                        r.split('/').filter(|s| s.starts_with('{')).collect::<BTreeSet<_>>()
                    };
                    assert!(
                        names(target).is_subset(&names(route)),
                        "{route}: {target} names a placeholder the route does not carry"
                    );
                }
                Read::Nothing => {
                    // These have a readable parent that is not what they change: the template a
                    // repository is generated from, the repository a patch is committed to (on
                    // a branch the body names), the signed-in user, and a federated actor.
                    let unrelated = [
                        "repos/{}/{}/generate",
                        "repos/{}/{}/diffpatch",
                        "user/gpg_key_verify",
                        "activitypub/actor/inbox",
                        "activitypub/actor/outbox",
                        "activitypub/repository-id/{}/inbox",
                        "activitypub/repository-id/{}/outbox",
                        "activitypub/user-id/{}/inbox",
                    ];
                    let parent = segments[..segments.len() - 1].join("/");
                    assert!(
                        !gets.contains(&parent) || unrelated.contains(&shaped.as_str()),
                        "{route}: {parent} can be read, so say how"
                    );
                }
            }
        }
    }

    /// The one entry read at a path that may no longer answer, on purpose: a rename is read at
    /// the old name, as `orgs/{org}/rename` is, because the old name answering 404 is the rename
    /// having gone through. The new name is in the body, which the remedy does not have.
    #[test]
    fn a_rename_is_read_at_the_old_name() {
        assert_eq!(read_back(Some("POST"), "orgs/acme/rename"), ReadBack::Path("orgs/acme".into()));
        assert_eq!(
            read_back(Some("POST"), "admin/users/ann/rename"),
            ReadBack::Path("users/ann".into())
        );
    }

    /// Bug this prevents: an admin write, a label removed from an issue, a topic, a secret or an
    /// avatar read back at its own path, which only takes a write. Each is read on what it
    /// changed, its query dropped with the rest of the write-only path.
    #[test]
    fn a_write_only_route_is_read_on_what_it_changed() {
        for (method, rel, read) in [
            ("DELETE", "admin/users/ann?purge=true", "users/ann"),
            ("PATCH", "admin/users/ann", "users/ann"),
            ("POST", "admin/users/ann/keys", "users/ann/keys"),
            ("DELETE", "admin/users/ann/keys/7", "users/ann/keys"),
            ("POST", "admin/users/ann/repos", "users/ann/repos"),
            ("POST", "org/acme/repos", "orgs/acme/repos"),
            ("DELETE", "users/ann/tokens/3", "users/ann/tokens"),
            ("DELETE", "repos/o/r/issues/5/labels/2", "repos/o/r/issues/5/labels"),
            ("PATCH", "repos/o/r/issues/5/comments/9", "repos/o/r/issues/comments/9"),
            ("PUT", "repos/o/r/issues/5/subscriptions/ann", "repos/o/r/issues/5/subscriptions"),
            ("POST", "repos/o/r/pulls/12/requested_reviewers", "repos/o/r/pulls/12"),
            ("PUT", "repos/o/r/topics/rust", "repos/o/r/topics"),
            ("PUT", "repos/o/r/actions/secrets/TOKEN", "repos/o/r/actions/secrets"),
            ("DELETE", "orgs/acme/actions/secrets/TOKEN", "orgs/acme/actions/secrets"),
            ("POST", "repos/o/r/avatar", "repos/o/r"),
            ("DELETE", "user/avatar", "user"),
            ("POST", "admin/cron/update_mirrors", "admin/cron"),
            ("PUT", "user/actions/secrets/TOKEN", "user/actions/secrets"),
            ("PUT", "user/block/ann", "user/list_blocked"),
            ("PUT", "orgs/acme/unblock/ann", "orgs/acme/list_blocked"),
            ("PUT", "admin/quota/groups/g/rules/r", "admin/quota/groups/g"),
            ("DELETE", "admin/quota/groups/g/users/ann", "admin/quota/groups/g/users"),
            ("POST", "admin/users/ann/quota/groups", "admin/users/ann/quota"),
        ] {
            assert_eq!(read_back(Some(method), rel), ReadBack::Path(read.into()), "{method} {rel}");
        }
        for rel in ["markdown", "user/activitypub/follow"] {
            assert_eq!(read_back(Some("PUT"), rel), ReadBack::Unreadable, "{rel}");
        }
    }

    #[test]
    fn a_read_is_read_again_where_it_was() {
        for method in [None, Some("GET"), Some("HEAD")] {
            assert_eq!(
                read_back(method, "repos/o/r/actions/runs/5/rerun"),
                ReadBack::Path("repos/o/r/actions/runs/5/rerun".into())
            );
        }
    }

    #[test]
    fn a_write_to_a_resource_is_read_at_that_resource() {
        assert_eq!(
            read_back(Some("PATCH"), "repos/o/r/issues/5?x=1"),
            ReadBack::Path("repos/o/r/issues/5?x=1".into())
        );
        // A repository named after a verb is not an action.
        assert_eq!(
            read_back(Some("DELETE"), "repos/o/merge"),
            ReadBack::Path("repos/o/merge".into())
        );
    }

    #[test]
    fn an_action_is_read_on_the_resource_it_acted_on() {
        for (method, rel, read) in [
            ("POST", "repos/o/r/actions/runs/5/rerun", "repos/o/r/actions/runs/5"),
            ("POST", "repos/o/r/actions/runs/5/cancel", "repos/o/r/actions/runs/5"),
            ("POST", "repos/o/r/actions/jobs/9/rerun", "repos/o/r/actions/jobs/9"),
            ("POST", "repos/o/r/actions/workflows/ci.yml/dispatches", "repos/o/r/actions/runs"),
            ("POST", "repos/o/r/convert", "repos/o/r"),
            ("POST", "repos/o/r/pulls/12/merge", "repos/o/r/pulls/12"),
            ("DELETE", "repos/o/r/pulls/12/merge", "repos/o/r/pulls/12"),
            ("POST", "repos/o/r/pulls/12/update?style=rebase", "repos/o/r/pulls/12"),
            ("POST", "repos/o/r/mirror-sync", "repos/o/r"),
            ("POST", "repos/o/r/push_mirrors-sync", "repos/o/r"),
            ("POST", "repos/o/r/transfer", "repos/o/r"),
            ("POST", "repos/o/r/transfer/accept", "repos/o/r"),
            ("PUT", "repos/o/r/issues/5/lock", "repos/o/r/issues/5"),
            ("PATCH", "repos/o/r/issues/5/pin/2", "repos/o/r/issues/5"),
            ("POST", "repos/o/r/issues/5/stopwatch/start", "repos/o/r/issues/5"),
        ] {
            assert_eq!(read_back(Some(method), rel), ReadBack::Path(read.into()), "{method} {rel}");
        }
    }

    #[test]
    fn an_action_nothing_reads_is_unreadable() {
        for rel in [
            "activitypub/actor/inbox",
            "repos/migrate",
            "repos/o/tpl/generate",
            "packages/o/npm/p/-/unlink",
        ] {
            assert_eq!(read_back(Some("POST"), rel), ReadBack::Unreadable, "{rel}");
        }
    }
}
