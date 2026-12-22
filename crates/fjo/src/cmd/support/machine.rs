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

    /// Render one document through the pipeline.
    pub fn render(&self, value: Value, term: &Term, out: &mut impl Write) -> Result<()> {
        self.pipeline().render(value, term, out)?;
        out.flush()?;
        Ok(())
    }
}

/// A field list as typed, trimmed, empties dropped: `"id, name,"` is `["id", "name"]`.
pub fn split_fields(list: &str) -> Vec<String> {
    list.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect()
}
