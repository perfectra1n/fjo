//! The label file, which `label export` writes and `label import` reads.
//!
//! One label per line, `#rrggbb name ; description ; flags`. The description and the flags
//! (`exclusive`, `archived`, or both comma-separated) are optional. The flags are the last field
//! and never the second, which is the description whatever it says; with flags, an empty
//! description is one the row does not set, so `#rrggbb name ; ; archived` leaves it alone.
//!
//! Blank lines and comments are skipped. A comment is a `#` followed by a space, a tab, another
//! `#` or nothing, which is what tells it apart from a row whose colour starts with `#`: so
//! `#00ff0 typo` is a bad row, not a comment.
//!
//! # Who else reads it
//!
//! `#rrggbb name ; description` is the legacy format of Forgejo's own label templates
//! (`options/label/Default`, `modules/label/parser.go`) and the format `tea labels create
//! --file` reads, so their files import here. The other way round holds for a file of plain
//! labels, which is what `export` writes for a label with neither flag. The flags field and
//! comments are the additions of Gitea's own CLI (`gt label import`): Forgejo's parser and tea
//! would read a flags field as part of the description, and Forgejo refuses a comment line.

use std::fmt::Write as _;
use std::str::FromStr;

use forgejo_core::error::{Error, Result};
use forgejo_core::types::HexColor;
use forgejo_model::Label;

use crate::cmd::support;
use crate::cmd::support::resolve::same_name_ci;

/// A label's colour: hex as typed in a file, or whatever the server holds for a label being
/// copied, which Forgejo accepted once and `clone` has no business refusing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LabelColor {
    Hex(HexColor),
    /// Not hex, exactly as the source server sent it (trimmed).
    AsStored(String),
}

impl LabelColor {
    /// A colour a server sent: hex when it is, as stored otherwise.
    pub fn from_server(color: &str) -> Self {
        color.parse().map_or_else(|_| Self::AsStored(color.trim().to_owned()), Self::Hex)
    }

    /// The value a create or edit sends: `#e11d21`, or the stored text.
    pub fn as_api(&self) -> &str {
        match self {
            Self::Hex(hex) => hex.as_api(),
            Self::AsStored(text) => text,
        }
    }
}

/// One label as a file row (or a label being copied) names it. `None` is a field the row does
/// not set: a new label gets the default, and `--update-existing` leaves it as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelSpec {
    pub name: String,
    pub color: LabelColor,
    /// Set by a row with a `;` after the name, even an empty one when no flags follow it.
    pub description: Option<String>,
    /// Set, both of them, by a row with a flags field.
    pub exclusive: Option<bool>,
    pub archived: Option<bool>,
}

impl From<&Label> for LabelSpec {
    /// A label as the server has it, every field set.
    fn from(label: &Label) -> Self {
        Self {
            name: label.name.clone(),
            color: LabelColor::from_server(&label.color),
            description: Some(label.description.clone()),
            exclusive: Some(label.exclusive),
            archived: Some(label.is_archived),
        }
    }
}

impl LabelSpec {
    /// The row for this label, or why no row can hold it.
    fn row(&self) -> std::result::Result<String, String> {
        let LabelColor::Hex(color) = &self.color else {
            return Err(format!("its colour {:?} is not RRGGBB hex", self.color.as_api()));
        };
        if self.name.contains(';') {
            return Err("its name contains ';', which separates the fields".to_owned());
        }
        if self.name.trim() != self.name {
            return Err("its name starts or ends with a space, which a row cannot keep".to_owned());
        }
        let description = self.description.as_deref().unwrap_or_default().trim();
        if [&self.name, description].iter().any(|t| t.contains(['\r', '\n'])) {
            return Err("its name or description has a line break".to_owned());
        }
        if description.rsplit_once(';').is_some_and(|(_, last)| flags(last).is_some()) {
            return Err(format!("its description {description:?} would read back as flags"));
        }
        let mut row = format!("{color} {}", self.name);
        let flags = self.flags();
        if !description.is_empty() || !flags.is_empty() {
            let _ = write!(row, " ;{description}");
        }
        if !flags.is_empty() {
            let _ = write!(row, " ;{}", flags.join(","));
        }
        // Proved by reading it back, so the two directions cannot disagree.
        let back = parse_row(&row, 1).ok().flatten();
        let trimmed = Self { description: Some(description.to_owned()), ..self.clone() };
        match back {
            Some(back) if back.effective() == trimmed.effective() => Ok(row),
            _ => Err("it does not read back as the same label".to_owned()),
        }
    }

    /// Every field as a new label would have it.
    fn effective(&self) -> (&str, &str, &str, bool, bool) {
        (
            &self.name,
            self.color.as_api(),
            self.description.as_deref().unwrap_or_default(),
            self.exclusive.unwrap_or_default(),
            self.archived.unwrap_or_default(),
        )
    }

    fn flags(&self) -> Vec<&'static str> {
        [(self.exclusive, "exclusive"), (self.archived, "archived")]
            .into_iter()
            .filter_map(|(on, flag)| on.unwrap_or_default().then_some(flag))
            .collect()
    }
}

/// Refuse two rows (each with its line) of one name: which of them is meant is a guess. Two that
/// differ in case alone are two labels to Forgejo, and an exact name tells them apart.
fn check_unique(rows: &[(usize, LabelSpec)]) -> Result<()> {
    let mut clashes = Vec::new();
    for (i, (line, spec)) in rows.iter().enumerate() {
        if let Some((first, _)) = rows[..i].iter().find(|(_, r)| r.name == spec.name) {
            clashes.push(format!("{:?} (line {first} and line {line})", spec.name));
        }
    }
    if clashes.is_empty() {
        return Ok(());
    }
    Err(support::usage(format!(
        "the label file names a label twice: {}; keep one of each",
        clashes.join(", ")
    )))
}

/// A whole label file, every row checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelFile(Vec<LabelSpec>);

impl LabelFile {
    /// The labels, in file order.
    pub fn specs(&self) -> &[LabelSpec] {
        &self.0
    }

    /// `labels` as a label file, descriptions trimmed. A label no row can hold is refused,
    /// saying why, rather than written as a row that would import as something else, pointing
    /// at `json_export`: the command that exports them whole.
    pub fn render(labels: &[Label], json_export: &str) -> Result<String> {
        let mut text = String::new();
        for label in labels {
            let row = LabelSpec::from(label).row().map_err(|why| {
                support::usage(format!(
                    "label {:?} cannot be written as a label file row: {why}; use `{json_export}` \
                     to keep it whole",
                    label.name
                ))
            })?;
            text.push_str(&row);
            text.push('\n');
        }
        Ok(text)
    }
}

/// What to say of `labels` that share a name, which a label file is a worse copy of: an import
/// refuses two of one name, and one of the names that differ in case alone is easily taken for the
/// other. `None` when there are none.
pub fn shared_names(labels: &[Label]) -> Option<String> {
    let (mut same, mut case) = (Vec::new(), Vec::new());
    for (i, label) in labels.iter().enumerate() {
        let name = label.name.as_str();
        let before = &labels[..i];
        if before.iter().any(|l| l.name == name) {
            if !same.contains(&name) {
                same.push(name);
            }
        } else if let Some(twin) = before.iter().find(|l| same_name_ci(&l.name, name)) {
            case.push(format!("{:?} and {name:?}", twin.name));
        }
    }
    let mut notes = Vec::new();
    if !same.is_empty() {
        let same: Vec<String> = same.iter().map(|name| format!("{name:?}")).collect();
        let same = same.join(", ");
        notes.push(format!(
            "note: several labels are called {same}, and `label import` refuses a file that has a \
             name twice"
        ));
    }
    if !case.is_empty() {
        notes.push(format!(
            "note: {} differ only in case; `label import` makes each of them",
            case.join(", ")
        ));
    }
    (!notes.is_empty()).then(|| notes.join("\n"))
}

impl FromStr for LabelFile {
    type Err = Error;

    /// Every row is checked before any label is used, and an error names its line, so a file
    /// with a typo on line 40 changes nothing.
    fn from_str(text: &str) -> Result<Self> {
        let mut rows = Vec::new();
        for (index, line) in text.lines().enumerate() {
            if let Some(spec) = parse_row(line, index + 1)? {
                rows.push((index + 1, spec));
            }
        }
        if rows.is_empty() {
            return Err(support::usage("the label file has no labels in it"));
        }
        check_unique(&rows)?;
        Ok(Self(rows.into_iter().map(|(_, spec)| spec).collect()))
    }
}

/// One line: `None` for a blank line or a comment.
fn parse_row(text: &str, line: usize) -> Result<Option<LabelSpec>> {
    let raw = text.trim().trim_start_matches('\u{feff}');
    if raw.is_empty() || is_comment(raw) {
        return Ok(None);
    }
    let bad = |what: String| support::usage(format!("line {line}: {what}"));
    let (head, rest) = match raw.split_once(';') {
        Some((head, rest)) => (head, Some(rest)),
        None => (raw, None),
    };
    let (color, name) = head.split_once(char::is_whitespace).unwrap_or((head, ""));
    let name = name.trim().to_owned();
    if name.is_empty() {
        return Err(bad(format!("{raw:?} needs a colour and a name, as `#e11d21 bug`")));
    }
    let color = LabelColor::Hex(color.parse::<HexColor>().map_err(|e| bad(e.to_string()))?);

    let mut spec = LabelSpec { name, color, description: None, exclusive: None, archived: None };
    if let Some(rest) = rest {
        let mut fields: Vec<&str> = rest.split(';').collect();
        // The flags are the last field, after the description, which may be empty.
        if let Some((exclusive, archived)) = fields[1..].last().and_then(|f| flags(f)) {
            (spec.exclusive, spec.archived) = (Some(exclusive), Some(archived));
            fields.pop();
        }
        if fields[1..].iter().any(|f| flags(f).is_some()) {
            return Err(bad(
                "write the flags as one last field, such as ` ;exclusive,archived`".to_owned()
            ));
        }
        // `name ; ;exclusive` sets the flags and says nothing about the description.
        let description = fields.join(";").trim().to_owned();
        if spec.exclusive.is_none() || !description.is_empty() {
            spec.description = Some(description);
        }
    }
    Ok(Some(spec))
}

/// A trimmed line that is a comment rather than a `#rrggbb` row.
fn is_comment(raw: &str) -> bool {
    raw.strip_prefix('#').is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\t', '#']))
}

/// A flags field, `exclusive`, `archived` or both, as `(exclusive, archived)`.
fn flags(field: &str) -> Option<(bool, bool)> {
    let (mut exclusive, mut archived) = (false, false);
    for flag in field.split(',').map(str::trim) {
        match flag {
            "exclusive" => exclusive = true,
            "archived" => archived = true,
            _ => return None,
        }
    }
    Some((exclusive, archived))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(name: &str, color: &str, description: Option<&str>) -> LabelSpec {
        LabelSpec {
            name: name.to_owned(),
            color: LabelColor::Hex(color.parse().unwrap()),
            description: description.map(str::to_owned),
            exclusive: None,
            archived: None,
        }
    }

    /// Rows copied from Forgejo's own `options/label/Default` template.
    #[test]
    fn a_forgejo_template_file_parses() {
        let file: LabelFile = "\
#ee0701 bug ; Something is not working
#cccccc duplicate ; This issue or pull request already exists
#84b6eb enhancement ; New feature
#128a0c help wanted ; Need some help
"
        .parse()
        .unwrap();
        let specs = file.specs();
        assert_eq!(specs.len(), 4);
        assert_eq!(specs[0], spec("bug", "ee0701", Some("Something is not working")));
        assert_eq!(specs[3].name, "help wanted");
    }

    #[test]
    fn comments_and_blank_lines_are_skipped() {
        let file: LabelFile = "# a comment\n\n## another\n#\n#00ff00 ok\n   \n".parse().unwrap();
        assert_eq!(file.specs(), [spec("ok", "00ff00", None)]);
    }

    /// A field the row leaves out is unset, not false or empty, so `--update-existing` leaves
    /// it alone.
    #[test]
    fn a_row_sets_only_the_fields_it_has() {
        let file: LabelFile =
            "#123456 good first issue ; ;archived,exclusive\n#123456 plain\n#123456 empty ;\n"
                .parse()
                .unwrap();
        let [flagged, plain, empty] = file.specs() else { panic!("three rows") };
        assert_eq!(flagged.name, "good first issue");
        assert_eq!(
            (&flagged.description, flagged.exclusive, flagged.archived),
            (&None, Some(true), Some(true))
        );
        assert_eq!((&plain.description, plain.exclusive, plain.archived), (&None, None, None));
        assert_eq!(empty.description.as_deref(), Some(""));
    }

    /// Bug this prevents: a label whose description is the word `archived` archived by an import,
    /// a template file of Forgejo's or tea's included, and refused by an export.
    #[test]
    fn a_description_that_is_the_name_of_a_flag_is_a_description() {
        for (description, exclusive) in [("archived", false), ("exclusive", true)] {
            let labels = [label("old", "e11d21", description, exclusive)];
            let text = LabelFile::render(&labels, "x").unwrap();
            let file: LabelFile = text.parse().unwrap();
            assert_eq!(
                file.specs()[0].effective(),
                LabelSpec::from(&labels[0]).effective(),
                "{text}"
            );
        }
        let file: LabelFile = "#e11d21 old ; archived\n".parse().unwrap();
        assert_eq!(file.specs(), [spec("old", "e11d21", Some("archived"))]);
    }

    #[test]
    fn a_bad_colour_names_its_line() {
        let e = "#00ff00 fine\n#00ff0 typo\n".parse::<LabelFile>().unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().starts_with("line 2: \"#00ff0\" is not a colour"), "{e}");
        let e = "\n\n#00ff00\n".parse::<LabelFile>().unwrap_err();
        assert!(e.to_string().starts_with("line 3: "), "{e}");
        let e = "#00ff00 x ;d ;exclusive ;more".parse::<LabelFile>().unwrap_err();
        assert!(e.to_string().contains("one last field"), "{e}");
        assert!("# only a comment\n".parse::<LabelFile>().is_err(), "no labels at all");
    }

    /// Bug this prevents: `bug` twice in one file, and the second row undoing the first.
    #[test]
    fn a_name_twice_is_refused_naming_both_lines() {
        let e = "#00ff00 bug\n#00ff00 docs\n#ff0000 bug\n".parse::<LabelFile>().unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("\"bug\" (line 1 and line 3)"), "{e}");
    }

    /// Bug this prevents: an export of a repository that has `bug` and `Bug`, as Forgejo lets it,
    /// that an import then refuses, with nothing said of it.
    #[test]
    fn what_an_export_warns_of_is_what_an_import_does_with_it() {
        let named = |names: &[&str]| {
            names.iter().map(|n| label(n, "e11d21", "", false)).collect::<Vec<_>>()
        };
        let import = |labels: &[Label]| {
            LabelFile::render(labels, "x").unwrap().parse::<LabelFile>().map(|f| f.specs().len())
        };
        let twins = named(&["bug", "docs", "Bug"]);
        assert_eq!(import(&twins).unwrap(), 3);
        let said = shared_names(&twins).unwrap();
        assert!(said.contains("\"bug\" and \"Bug\" differ only in case"), "{said}");

        let same = named(&["bug", "bug", "bug", "docs"]);
        assert!(import(&same).is_err());
        let said = shared_names(&same).unwrap();
        assert!(said.contains("called \"bug\", and `label import` refuses"), "{said}");

        assert_eq!(shared_names(&named(&["bug", "docs"])), None);
    }

    fn label(name: &str, color: &str, description: &str, exclusive: bool) -> Label {
        serde_json::from_value(serde_json::json!({
            "id": 1, "name": name, "color": color, "description": description,
            "exclusive": exclusive, "is_archived": false
        }))
        .unwrap()
    }

    #[test]
    fn render_then_parse_round_trips() {
        let labels = [
            label("bug", "e11d21", "Something is broken", false),
            label("scope/one", "#0075CA", "", true),
            label("two  spaces", "fff", "", false),
        ];
        let text = LabelFile::render(&labels, "fjo label export --json").unwrap();
        assert_eq!(
            text,
            "#e11d21 bug ;Something is broken\n#0075ca scope/one ; ;exclusive\n#ffffff two  spaces\n"
        );
        let back: LabelFile = text.parse().unwrap();
        for (got, label) in back.specs().iter().zip(&labels) {
            assert_eq!(got.effective(), LabelSpec::from(label).effective());
        }
    }

    /// A description's surrounding spaces are not worth refusing an export over: they are
    /// trimmed, as Forgejo's own template parser trims them.
    #[test]
    fn a_description_is_trimmed_on_export() {
        let text =
            LabelFile::render(&[label("bug", "e11d21", "  spaced out \t", false)], "x").unwrap();
        assert_eq!(text, "#e11d21 bug ;spaced out\n");
    }

    /// Bug this prevents: a label exported as a row that imports as a different label, or an
    /// export refused without saying what is wrong.
    #[test]
    fn a_label_no_row_can_hold_is_refused_with_the_reason() {
        for (bad, why) in [
            (label("a;b", "e11d21", "", false), "contains ';'"),
            (label("x", "e11d21", "two\nlines", false), "line break"),
            (label("y", "e11d21", "fixed; archived", false), "would read back as flags"),
            (label(" padded", "e11d21", "", false), "starts or ends with a space"),
            (label("z", "red", "", false), "is not RRGGBB hex"),
        ] {
            let e = LabelFile::render(&[bad], "fjo label export --json -R o/r")
                .unwrap_err()
                .to_string();
            assert!(
                e.contains(why) && e.contains("`fjo label export --json -R o/r`"),
                "{why}: {e}"
            );
        }
    }

    #[test]
    fn a_colour_the_server_holds_is_copied_as_it_is() {
        assert_eq!(LabelColor::from_server("E11D21").as_api(), "#e11d21");
        assert_eq!(LabelColor::from_server(" red ").as_api(), "red");
    }
}
