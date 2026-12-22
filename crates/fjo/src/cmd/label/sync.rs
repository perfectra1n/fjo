//! Make a scope's labels match a list: what `label clone` and `label import` both do, so the two
//! cannot drift apart. `label create` makes its label through [`create`] too.

use forgejo_core::error::render::Command;
use forgejo_core::error::{Error, Result};
use forgejo_model::Label;

use super::file::{LabelColor, LabelSpec};
use crate::cmd::issue::shared::{self, Cx, LabelPatch};
use crate::cmd::support;
use crate::cmd::support::resolve::{self, LabelScope, Matching, Miss, same_name_ci};
use crate::cmd::support::steps::Steps;

/// What to do with a wanted label whose name the scope already has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnExisting {
    /// Leave it alone: a label in use carries meaning a file or another repository should not
    /// silently replace.
    Skip,
    /// Change it (`--update-existing`), in these fields.
    Update(Fields),
}

/// Which fields an update sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fields {
    /// Those the wanted label sets ([`LabelSpec`]'s `Some`s): `label import`, whose row may
    /// leave the description or the flags out.
    Set,
    /// Colour, description and `exclusive`, never the archived state: `label clone`, which
    /// copies what a label means onto one of the same name and leaves whether it is in use to
    /// the repository that has it. ([`shared::patch_label`] sends the state it has, which
    /// Forgejo would otherwise reset.)
    Copied,
}

/// What to do with wanted labels whose names differ in case alone. Forgejo can have both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Twins {
    /// Each is a label of its own, and stands for the one of exactly its name: `label import`,
    /// whose file names both.
    Both,
    /// They are one label: `label clone`, where every name is matched ignoring case. The one the
    /// scope has by exactly that name is written, and otherwise the first.
    One,
}

/// What [`sync`] did.
#[derive(Debug, Default)]
pub struct SyncReport {
    pub created: Vec<Label>,
    /// Those that were there and are now as wanted, the ones that already were included.
    pub updated: Vec<Label>,
    /// Names left alone because they exist.
    pub skipped: Vec<String>,
    /// The first write a dry run withheld. The preview lists every one.
    pub withheld: Option<Error>,
}

/// Create what `scope` lacks, and update or skip what it has, comparing names with
/// [`same_name_ci`], as every lookup by name does.
///
/// A wanted name given twice is written once, with a note naming the copy left out (an import file
/// refuses that earlier, with its lines); names that differ in case alone are as `twins` says. A
/// name the scope holds several labels for is left
/// alone, with a note: which one to update would be a guess. A label that is already as wanted is
/// not sent. Labels are written in `wanted`'s order. A write a dry run withheld does not stop the
/// run, so the preview shows every row; any other failure does, and says what was done before it.
///
/// `verb` is what is done with a label (`copy`), and `retry` the command that does the rest: this
/// one again, which finds the labels already written there and as wanted.
pub async fn sync(
    cx: &Cx,
    scope: &LabelScope,
    wanted: &[LabelSpec],
    on_existing: OnExisting,
    twins: Twins,
    verb: &str,
    retry: impl Fn() -> Command,
) -> Result<SyncReport> {
    let mut report = SyncReport::default();
    let mut steps = Steps::default();
    let existing = resolve::labels(&cx.api, scope).await?;
    let there = |name: &str| existing.iter().any(|l| l.name == name);
    for (i, spec) in wanted.iter().enumerate() {
        let name = &spec.name;
        let (before, after) = (&wanted[..i], &wanted[i + 1..]);
        let same = |s: &&LabelSpec| same_name_ci(&s.name, name);
        let kept = match twins {
            Twins::Both => before.iter().find(|s| s.name == *name),
            Twins::One if there(name) => before.iter().find(|s| s.name == *name),
            Twins::One => before
                .iter()
                .chain(after)
                .filter(same)
                .find(|s| there(&s.name))
                .or_else(|| before.iter().find(same)),
        };
        if let Some(kept) = kept {
            support::warn(&format!(
                "note: {name:?} is named twice, ignoring case; only {:?} is written",
                kept.name
            ));
            continue;
        }
        // Exact case wins; several matches ignoring case with none exact are ambiguous.
        let twin = twins == Twins::Both && before.iter().chain(after).any(|s| same(&s));
        let matching = if twin { Matching::Exact } else { Matching::IgnoreCase };
        let hit = resolve::pick(&existing, name, |l| l.name.as_str(), matching);
        let (written, into, done) = match (hit, on_existing) {
            (Err(Miss::None { .. }), _) => {
                (create(cx, scope, spec).await, &mut report.created, "created")
            }
            (Ok(_), OnExisting::Skip) => {
                report.skipped.push(name.clone());
                continue;
            }
            (Ok(target), OnExisting::Update(fields)) => {
                let patch = patch(spec, fields);
                if already(target, &patch) {
                    report.updated.push(target.clone());
                    continue;
                }
                let updated = shared::patch_label(cx, scope, target, &patch).await;
                (updated, &mut report.updated, "updated")
            }
            (Err(Miss::Ambiguous { hits }), _) => {
                support::warn(&format!(
                    "note: left {name:?} alone: {} labels in {scope} match it ignoring case, and \
                     no single one exactly",
                    hits.len()
                ));
                continue;
            }
        };
        match written {
            Ok(label) => {
                into.push(label);
                steps.done(format!("label {name} was {done}"));
            }
            Err(e) if forgejo_core::dry_run::withheld(&e) => {
                report.withheld.get_or_insert(e);
            }
            Err(e) => {
                let retry = steps.reports(&e).then(|| retry().into());
                return Err(steps.failed(format!("{verb} label {name}"), e, retry));
            }
        }
    }
    Ok(report)
}

/// Create one label. A field the spec leaves unset is not sent, so Forgejo's default applies.
pub async fn create(cx: &Cx, scope: &LabelScope, spec: &LabelSpec) -> Result<Label> {
    let body = forgejo_model::CreateLabelOption {
        name: spec.name.clone(),
        color: spec.color.as_api().to_owned(),
        description: spec.description.clone(),
        exclusive: spec.exclusive,
        is_archived: spec.archived,
    };
    match scope {
        LabelScope::Repo(slug) => cx.api.issue().create_label(&slug.owner, &slug.name, &body).await,
        LabelScope::Org(org) => cx.api.org().create_label(org, &body).await,
    }
}

/// The sparse patch that gives a label `spec`'s `fields`. Its name is never sent, so a case-only
/// difference does not rename it.
fn patch(spec: &LabelSpec, fields: Fields) -> LabelPatch {
    LabelPatch {
        color: Some(spec.color.as_api().to_owned()),
        description: spec.description.clone(),
        exclusive: spec.exclusive,
        is_archived: match fields {
            Fields::Set => spec.archived,
            Fields::Copied => None,
        },
        ..LabelPatch::default()
    }
}

/// Whether `label` already has everything `patch` sets.
fn already(label: &Label, patch: &LabelPatch) -> bool {
    let color = LabelColor::from_server(&label.color);
    patch.color.as_deref().is_none_or(|c| c == color.as_api())
        && patch.description.as_ref().is_none_or(|d| *d == label.description)
        && patch.exclusive.is_none_or(|e| e == label.exclusive)
        && patch.is_archived.is_none_or(|a| a == label.is_archived)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::error::ErrorKind;
    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;
    use forgejo_core::types::RepoSlug;

    use super::super::file::LabelFile;
    use super::*;
    use crate::cmd::support::testing as t;
    use crate::global::GlobalOpts;
    use crate::output::Term;
    use crate::output::capture::Buffer;

    async fn go(cx: &Cx, wanted: &[LabelSpec], on_existing: OnExisting) -> Result<SyncReport> {
        let scope = LabelScope::Repo(RepoSlug::new("o", "r"));
        sync(cx, &scope, wanted, on_existing, Twins::One, "copy", || Command::new("again")).await
    }

    const PATH: &str = "/api/v1/repos/o/r/labels";

    fn cx(fake: Arc<FakeTransport>, buf: &Buffer) -> Cx {
        Cx::for_test(
            t::api(fake),
            Some(RepoSlug::new("o", "r")),
            Term::piped(),
            &GlobalOpts::default(),
            forgejo_client::fields::FIELDS_LABEL,
            buf,
        )
    }

    fn forge() -> Arc<FakeTransport> {
        let fake = t::on(
            t::transport(),
            "GET",
            PATH,
            t::one_page(r#"[{"id":4,"name":"Bug","color":"000000","description":""}]"#),
        );
        let fake = t::on(fake, "POST", PATH, Canned::json(201, r#"{"id":5,"name":"docs"}"#));
        Arc::new(t::on(fake, "PATCH", &format!("{PATH}/4"), Canned::json(200, r#"{"id":4}"#)))
    }

    fn wanted() -> Vec<LabelSpec> {
        let file: LabelFile = "#e11d21 bug ;Broken ;exclusive\n#0075ca docs\n".parse().unwrap();
        file.specs().to_vec()
    }

    #[tokio::test]
    async fn existing_labels_are_skipped_unless_updating() {
        let (fake, buf) = (forge(), Buffer::default());
        let report = go(&cx(fake.clone(), &buf), &wanted(), OnExisting::Skip).await.unwrap();
        assert_eq!(report.skipped, ["bug"]);
        assert_eq!(report.created.len(), 1);
        assert!(t::calls(&fake, "PATCH", &format!("{PATH}/4")).is_empty());
        assert_eq!(t::body(&fake, "POST", PATH)["name"], "docs");

        let (fake, buf) = (forge(), Buffer::default());
        let report =
            go(&cx(fake.clone(), &buf), &wanted(), OnExisting::Update(Fields::Set)).await.unwrap();
        assert_eq!((report.updated.len(), report.created.len()), (1, 1));
        assert_eq!(
            t::body(&fake, "PATCH", &format!("{PATH}/4")),
            serde_json::json!({"color": "#e11d21", "description": "Broken", "exclusive": true,
                "is_archived": false})
        );
    }

    /// Bug this prevents: `import --update-existing` of a bare `#rrggbb name` row clearing the
    /// label's description and flags.
    #[test]
    fn an_update_sends_only_what_the_row_sets() {
        let file: LabelFile = "#e11d21 bug\n".parse().unwrap();
        let sent = serde_json::to_value(patch(&file.specs()[0], Fields::Set)).unwrap();
        assert_eq!(sent, serde_json::json!({"color": "#e11d21"}));
    }

    /// `clone` sends what it always sent onto an existing label: never the archived state.
    #[test]
    fn a_clone_update_leaves_the_archived_state_alone() {
        let label: Label = serde_json::from_value(serde_json::json!({
            "id": 1, "name": "bug", "color": "e11d21", "description": "d",
            "exclusive": true, "is_archived": true
        }))
        .unwrap();
        let sent = serde_json::to_value(patch(&LabelSpec::from(&label), Fields::Copied)).unwrap();
        assert_eq!(
            sent,
            serde_json::json!({"color": "#e11d21", "description": "d", "exclusive": true})
        );
    }

    /// Bug this prevents: a clone source holding `docs` and `DOCS` creating both. The later one
    /// is left out, with a note.
    #[tokio::test]
    async fn a_name_twice_in_the_source_is_written_once() {
        let (fake, buf) = (forge(), Buffer::default());
        let mut twice = wanted();
        twice.push(LabelSpec { name: "DOCS".to_owned(), ..twice[1].clone() });
        let report = go(&cx(fake.clone(), &buf), &twice, OnExisting::Skip).await.unwrap();
        assert_eq!(report.created.len(), 1);
        assert_eq!(t::calls(&fake, "POST", PATH).len(), 1);
    }

    /// Bug this prevents: a target's `Bug` updated from the source's `bug` because that came first,
    /// and the source's own `Bug` left out.
    #[tokio::test]
    async fn of_two_in_the_source_the_one_of_the_exact_name_is_copied() {
        let file: LabelFile = "#111111 bug\n#222222 Bug\n#333333 BUG\n".parse().unwrap();
        let mut both = file.specs().to_vec();
        for _ in 0..2 {
            let (fake, buf) = (forge(), Buffer::default());
            let update = OnExisting::Update(Fields::Copied);
            let report = go(&cx(fake.clone(), &buf), &both, update).await.unwrap();
            assert_eq!((report.updated.len(), report.created.len()), (1, 0));
            assert_eq!(t::body(&fake, "PATCH", &format!("{PATH}/4"))["color"], "#222222");
            both.reverse();
        }
    }

    /// Bug this prevents: an import of `bug` and `Bug` that makes one of them, or writes both onto
    /// the one label that is there.
    #[tokio::test]
    async fn two_of_a_file_are_the_labels_of_exactly_their_names() {
        let file: LabelFile = "#111111 bug\n#222222 Bug\n".parse().unwrap();
        let (fake, buf) = (forge(), Buffer::default());
        let scope = LabelScope::Repo(RepoSlug::new("o", "r"));
        let update = OnExisting::Update(Fields::Set);
        let again = || Command::new("again");
        let cx = cx(fake.clone(), &buf);
        let report = sync(&cx, &scope, file.specs(), update, Twins::Both, "import", again).await;
        let report = report.unwrap();
        assert_eq!((report.updated.len(), report.created.len()), (1, 1));
        assert_eq!(t::body(&fake, "PATCH", &format!("{PATH}/4"))["color"], "#222222");
        assert_eq!(t::body(&fake, "POST", PATH)["name"], "bug");
    }

    /// Bug this prevents: patching whichever of two `bug` labels the listing returned first.
    #[tokio::test]
    async fn several_existing_matches_are_left_alone() {
        let fake = t::on(
            t::transport(),
            "GET",
            PATH,
            t::one_page(
                r#"[{"id":4,"name":"Bug","color":"000000"},{"id":6,"name":"BUG","color":"000000"}]"#,
            ),
        );
        let fake =
            Arc::new(t::on(fake, "POST", PATH, Canned::json(201, r#"{"id":5,"name":"docs"}"#)));
        let buf = Buffer::default();
        let report =
            go(&cx(fake.clone(), &buf), &wanted(), OnExisting::Update(Fields::Set)).await.unwrap();
        assert_eq!((report.updated.len(), report.created.len()), (0, 1), "docs alone");
        assert!(t::requests(&fake).iter().all(|r| !r.starts_with("PATCH")));
    }

    /// An exact match wins over others that differ only in case, as in every lookup by name.
    #[tokio::test]
    async fn an_exact_match_wins_over_case_variants() {
        let labels =
            r#"[{"id":4,"name":"Bug","color":"000000"},{"id":6,"name":"bug","color":"000000"}]"#;
        let fake = t::on(t::transport(), "GET", PATH, t::one_page(labels));
        let fake = t::on(fake, "PATCH", &format!("{PATH}/6"), Canned::json(200, r#"{"id":6}"#));
        let fake =
            Arc::new(t::on(fake, "POST", PATH, Canned::json(201, r#"{"id":5,"name":"docs"}"#)));
        let buf = Buffer::default();
        let report =
            go(&cx(fake.clone(), &buf), &wanted(), OnExisting::Update(Fields::Set)).await.unwrap();
        assert_eq!(report.updated.len(), 1);
        assert_eq!(t::calls(&fake, "PATCH", &format!("{PATH}/6")).len(), 1, "the exact one");
    }

    /// Names are compared as every lookup compares them: `Ärger` is `ärger`.
    #[tokio::test]
    async fn names_fold_beyond_ascii() {
        let fake = t::on(
            t::transport(),
            "GET",
            PATH,
            t::one_page(r#"[{"id":4,"name":"Ärger","color":"000000"}]"#),
        );
        let fake = Arc::new(fake);
        let buf = Buffer::default();
        let file: LabelFile = "#e11d21 ärger\n".parse().unwrap();
        let report = go(&cx(fake.clone(), &buf), file.specs(), OnExisting::Skip).await.unwrap();
        assert_eq!(report.skipped, ["ärger"]);
        assert!(t::requests(&fake).iter().all(|r| r.starts_with("GET")));
    }

    /// Bug this prevents: a dry run of an import stopping at the first withheld write, so the
    /// preview showed one row of many.
    #[tokio::test]
    async fn a_dry_run_previews_every_row() {
        use forgejo_core::dry_run::{DryRunLog, DryRunTransport};
        let fake = Arc::new(t::on(t::transport(), "GET", PATH, t::one_page("[]")));
        let log = DryRunLog::new();
        let api = forgejo_client::Api::new(
            forgejo_core::http::Client::builder(t::BASE, forgejo_core::http::Auth::token("t"))
                .transport(Arc::new(DryRunTransport::new(fake, log.clone())))
                .build()
                .unwrap(),
        );
        let buf = Buffer::default();
        let cx = Cx::for_test(
            api,
            Some(RepoSlug::new("o", "r")),
            Term::piped(),
            &GlobalOpts::default(),
            forgejo_client::fields::FIELDS_LABEL,
            &buf,
        );
        let report = go(&cx, &wanted(), OnExisting::Skip).await.unwrap();
        assert!(report.withheld.is_some());
        assert_eq!(log.entries().len(), 2, "both rows are in the preview");
    }

    /// Bug this prevents: a label that is already as wanted sent again, which made a retry repeat
    /// what the run before it had done.
    #[tokio::test]
    async fn a_label_already_as_wanted_is_not_sent() {
        let have =
            r#"[{"id":4,"name":"bug","color":"E11D21","description":"Broken","exclusive":true}]"#;
        let fake = t::on(t::transport(), "GET", PATH, t::one_page(have));
        let (fake, buf) = (Arc::new(fake), Buffer::default());
        let file: LabelFile = "#e11d21 bug ;Broken ;exclusive\n".parse().unwrap();
        let update = OnExisting::Update(Fields::Set);
        let report = go(&cx(fake.clone(), &buf), file.specs(), update).await.unwrap();
        assert_eq!(report.updated.len(), 1);
        assert!(t::requests(&fake).iter().all(|r| r.starts_with("GET")), "{fake:?}");
    }

    /// A real failure halfway says what was done before it, and the command that does the rest.
    #[tokio::test]
    async fn a_failure_halfway_says_what_was_done() {
        let fake = t::on(t::transport(), "GET", PATH, t::one_page("[]"));
        let fake = Arc::new(t::on_fn(fake, "POST", PATH, |c| {
            if c.body_str().contains("docs") {
                Canned::json(422, r#"{"message":"bad"}"#)
            } else {
                Canned::json(201, r#"{"id":5,"name":"bug"}"#)
            }
        }));
        let buf = Buffer::default();
        let e = go(&cx(fake, &buf), &wanted(), OnExisting::Skip).await.unwrap_err();
        let ErrorKind::PartlyDone { what, failed, retry, .. } = e.kind() else { panic!("{e:?}") };
        assert_eq!(
            (what.as_str(), failed[0].0.as_str()),
            ("label bug was created", "copy label docs")
        );
        assert_eq!(retry[0].to_string(), "fjo again");
    }
}
