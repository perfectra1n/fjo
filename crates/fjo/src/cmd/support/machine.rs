//! The compiled `--json` / `--jq` / `--template` triad.
//!
//! Six modules each held these same three fields and the same `pipeline()` built from them.
//! Owning the compiled [`Filter`] and [`Template`] separately from the borrowed [`Pipeline`] is
//! the reason it has to be a struct at all: a `--jq` expression is compiled **once**, before the
//! first request, and then applied to every page.
//!
//! Compiling early is not an optimisation. A typo in `--jq` has to be a usage error *before* the
//! command sends anything, or the user gets a mutation followed by a filter error.

use std::io::Write;

use forgejo_core::error::Result;
use serde_json::Value;

use crate::global::GlobalOpts;
use crate::output::{Filter, Pipeline, Template, Term};

/// `--json`'s field selection plus the compiled `--jq` and `--template`.
#[derive(Debug, Default)]
pub struct Triad {
    fields: Option<Vec<String>>,
    /// `--csv` or JSON, for whatever `fields` selects.
    encoding: crate::output::Encoding,
    filter: Option<Filter>,
    template: Option<Template>,
}

impl Triad {
    /// Compile `--jq` and `--template`, carrying an already-resolved `--json` selection.
    ///
    /// The selection is passed in rather than resolved here because *which* field table to
    /// validate against is the caller's business, and because a bare `--json` has to be answered
    /// and the command stopped — a decision a constructor cannot express.
    pub fn compile(globals: &GlobalOpts, fields: Option<Vec<String>>) -> Result<Self> {
        Ok(Self {
            fields,
            encoding: globals.encoding,
            filter: globals.jq.as_deref().map(Filter::compile).transpose()?,
            template: globals.template.as_deref().map(Template::parse).transpose()?,
        })
    }

    /// Compile the triad for output that no field table describes — `fjo api` and `fjo web`
    /// answer for endpoints this build may not know. `--json a,b` selects those keys as typed,
    /// and a bare `--json` selects nothing away: the whole document.
    ///
    /// The one place such a list is split, so the callers cannot disagree about what bare
    /// `--json` means (they did: one projected everything away and printed `{}`).
    pub fn untabled(globals: &GlobalOpts) -> Result<Self> {
        let fields = globals.json.as_deref().map(split_fields).filter(|f| !f.is_empty());
        if globals.encoding == crate::output::Encoding::Csv && fields.is_none() {
            return Err(super::usage(
                "this output has no field list to choose from; name the columns, as in \
                 --csv id,name",
            ));
        }
        Self::compile(globals, fields)
    }

    pub fn pipeline(&self) -> Pipeline<'_> {
        Pipeline::new()
            .fields(self.fields.as_deref())
            .encoding(self.encoding)
            .jq(self.filter.as_ref())
            .template(self.template.as_ref())
    }

    /// True when the caller asked for machine-readable output, so the human view is skipped.
    ///
    /// All three flags, not just `--json`: a command that checked only `--json` would print the
    /// human table *and* the filtered document for `--jq`.
    pub fn is_explicit(&self) -> bool {
        self.fields.is_some() || self.filter.is_some() || self.template.is_some()
    }

    /// Whether what is printed is a CSV table, header and all: `--csv`, with nothing after it to
    /// turn its rows into something else.
    pub fn is_csv(&self) -> bool {
        self.encoding == crate::output::Encoding::Csv
            && self.filter.is_none()
            && self.template.is_none()
    }

    /// Whether machine output selects `field`: always, unless `--json` (or `--csv`) names only
    /// others. For a command that answers a field with requests of its own.
    pub fn selects(&self, field: &str) -> bool {
        self.is_explicit()
            && self.fields.as_ref().is_none_or(|f| f.iter().any(|name| name == field))
    }

    /// Render one document through the pipeline.
    pub fn render(&self, value: Value, term: &Term, out: &mut impl Write) -> Result<()> {
        self.pipeline().render(value, term, out)?;
        out.flush()?;
        Ok(())
    }

    /// Render one record of a stream through the pipeline (see [`Pipeline::render_record`]).
    pub fn render_record(
        &self,
        value: Value,
        term: &Term,
        header: crate::output::csv::Header,
        out: &mut impl Write,
    ) -> Result<()> {
        self.pipeline().render_record(value, term, header, out)
    }
}

/// A field list as typed, trimmed, empties dropped: `"id, name,"` is `["id", "name"]`.
pub fn split_fields(list: &str) -> Vec<String> {
    list.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::error::ErrorKind;
    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::interact::cancelled;
    use crate::cmd::support::testing;

    /// Bug this prevents: a filter that fails on the answer to a write exiting 2, a usage
    /// error, as if nothing had been sent; and "a request already sent may still have completed"
    /// said of a command that had sent none.
    #[test]
    fn what_ends_a_command_after_its_write_says_that_one_was_sent() {
        let label = testing::one_page(r#"[{"id":1,"name":"bug","color":"ff0000"}]"#);
        let fake = testing::on(testing::transport(), "GET", "/api/v1/repos/o/r/labels", label);
        let made = Canned::json(201, r#"{"id":2,"name":"new","color":"00ff00"}"#);
        let fake = Arc::new(testing::on(fake, "POST", "/api/v1/repos/o/r/labels", made));
        let jq = ["-R", "o/r", "--json", "name", "--jq", ".name + 1"];
        let run = |words: &[&str]| {
            let argv: Vec<&str> = words.iter().chain(&jq).copied().collect();
            testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err()
        };

        let read = run(&["label", "list"]);
        assert_eq!(read.exit_code(), 2, "{read:?}");

        let wrote = run(&["label", "create", "new"]);
        assert_eq!(wrote.exit_code(), 1, "{wrote:?}");
        assert!(wrote.to_string().starts_with("the change was sent, but"), "{wrote}");

        // `run_argv` starts a new session when it is done.
        assert!(matches!(cancelled().kind(), ErrorKind::Cancelled { after_write: false }));
        crate::session::note_write();
        assert!(matches!(cancelled().kind(), ErrorKind::Cancelled { after_write: true }));
    }
}
