//! The form of a YAML issue template: what it asks, how it is filled in as text, and the body of
//! the issue that Forgejo's own page makes of the answers.
//!
//! The API has no way to send the answers of a form. It lists the fields, and takes a body. So the
//! body is made here, the way the web page's is (`RenderToMarkdown` in
//! `modules/issue/template/template.go`), for whatever reads issues by their headings. One thing
//! differs: a browser sends an answer of several lines with carriage returns, and none are here.
//!
//! As text, each field starts with a comment that names it, so that a file or an editor can hold
//! the answers and nothing of the form's own wording ends up in one:
//!
//! ```text
//! <!-- fjo-field browser: Browser (required, pick one) -->
//! - [ ] Firefox
//! - [x] Chrome
//! ```
//!
//! A line of an answer that starts as such a comment does is written with a backslash in front,
//! which is taken off again. Read as a comment it would take the answers after it along.

use forgejo_core::Result;
use forgejo_model::{IssueFormField, IssueFormFieldType, IssueFormFieldVisible, IssueTemplate};
use serde_json::Value;

use crate::cmd::support::interact::{self, Whence};
use crate::cmd::support::{self, usage};

const FIELD: &str = "<!-- fjo-field ";
const WORDS: &str = "<!-- fjo-text";
const END: &str = "-->";
/// What both comments start with.
const MARK: &str = "<!-- fjo-";

/// The fields of a template that is a form.
pub struct Form {
    name: String,
    fields: Vec<Field>,
}

struct Field {
    id: String,
    label: String,
    hide_label: bool,
    description: String,
    required: bool,
    on_form: bool,
    in_content: bool,
    kind: Kind,
}

enum Kind {
    /// Text of the form itself.
    Words(String),
    Line {
        value: String,
        placeholder: String,
        number: bool,
        pattern: String,
    },
    Text {
        value: String,
        placeholder: String,
        render: String,
    },
    /// A dropdown. `list` writes each choice on a line of its own.
    Pick {
        options: Vec<Choice>,
        many: bool,
        list: bool,
        default: Option<usize>,
    },
    Tick(Vec<Choice>),
}

struct Choice {
    label: String,
    required: bool,
    on_form: bool,
    in_content: bool,
}

impl Choice {
    /// The option as it is offered.
    fn asked(&self) -> String {
        let must = if self.required { " (required)" } else { "" };
        format!("{}{must}", one_line(&self.label))
    }
}

/// What was given for a field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Text(String),
    /// Which of its options, by index.
    Picked(Vec<usize>),
}

/// A field as it is asked at a prompt.
pub struct Question<'a> {
    pub label: String,
    pub help: Option<String>,
    pub what: What<'a>,
}

pub enum What<'a> {
    /// Nothing to answer: the form explains something.
    Say(&'a str),
    Line {
        default: &'a str,
    },
    Text {
        default: &'a str,
    },
    One {
        options: Vec<String>,
        start: usize,
    },
    Many {
        options: Vec<String>,
        on: Vec<usize>,
    },
}

/// What the picker of a dropdown that may be left alone offers first.
const NONE: &str = "(none)";

impl Form {
    /// The form of `template`, if it is one.
    pub fn of(template: &IssueTemplate) -> Option<Self> {
        let fields: Vec<Field> = template.body.iter().map(Field::of).collect();
        (!fields.is_empty()).then(|| Self { name: template.name.clone(), fields })
    }

    /// Whether `text` holds fields of a form, of whatever template.
    pub fn is_filled_in(text: &str) -> bool {
        without_mark(text).lines().any(|line| line.starts_with(FIELD))
    }

    /// Whether `text` starts as a form does. One that holds a field further down may be about forms.
    pub fn starts(text: &str) -> bool {
        let first = without_mark(text).trim_start();
        first.starts_with(FIELD) || first.starts_with(WORDS)
    }

    /// The labels of the fields that have to be filled in.
    pub fn required(&self) -> Vec<&str> {
        let asks = |f: &&Field| f.required || f.choices().iter().any(|o| o.required);
        self.fields.iter().filter(asks).map(|f| f.label.as_str()).collect()
    }

    /// The form to fill in, with the values the template starts from.
    pub fn blank(&self) -> String {
        let answers: Vec<Answer> = self.fields.iter().map(Field::default).collect();
        self.text(&answers)
    }

    /// The form with `answers`, which may stop short of its last fields.
    fn text(&self, answers: &[Answer]) -> String {
        let mut out = String::new();
        for (i, field) in self.fields.iter().enumerate().filter(|(_, f)| f.on_form) {
            let start = field.default();
            field.write(answers.get(i).unwrap_or(&start), &mut out);
        }
        out
    }

    /// The body of the issue, from `text`, the form filled in.
    pub fn read(&self, text: &str) -> Result<String> {
        let mut answers: Vec<Option<Answer>> = self.fields.iter().map(|_| None).collect();
        let mut problems = Vec::new();
        for (id, said) in self.sections(without_mark(text))? {
            // Forgejo numbers a text of the form that has no id, and a field may have that number.
            let asked = |f: &Field| f.on_form && !matches!(f.kind, Kind::Words(_));
            let at = id.and_then(|id| self.fields.iter().position(|f| asked(f) && f.id == id));
            let Some((at, slot)) = at.and_then(|at| Some((at, answers.get_mut(at)?))) else {
                match (id, said.trim()) {
                    // Also with nothing under it: it may be a line of the answer before it.
                    (Some(id), _) => problems.push(format!("it has no field {id:?}{ESCAPE}")),
                    (None, "") => {}
                    (None, said) => problems.push(format!(
                        "{:?} is not under any field",
                        said.lines().next().unwrap_or_default()
                    )),
                }
                continue;
            };
            if slot.is_some() {
                problems.push(format!("{:?} is there twice", self.fields[at].label));
                continue;
            }
            match self.fields[at].parse(said) {
                Ok(answer) => *slot = Some(answer),
                Err(why) => {
                    problems.push(why);
                    *slot = Some(self.fields[at].default());
                }
            }
        }
        let answers: Vec<Answer> = answers
            .into_iter()
            .zip(&self.fields)
            .map(|(answer, field)| match answer {
                Some(answer) => answer,
                None if field.on_form => field.nothing(),
                None => field.default(),
            })
            .collect();
        problems.extend(self.fields.iter().zip(&answers).filter_map(|(f, a)| f.problem(a)));
        if !problems.is_empty() {
            return Err(usage(format!(
                "the issue form {:?} is not filled in right: {}",
                self.name,
                problems.join("; ")
            )));
        }
        Ok(self.body(&answers))
    }

    /// The parts of `text`: the id of a field and what is under it, with `None` for what is under
    /// none.
    fn sections<'t>(&self, text: &'t str) -> Result<Vec<(Option<&'t str>, &'t str)>> {
        let mut parts = Vec::new();
        let (mut id, mut rest) = (None, text);
        loop {
            let next = marker(rest);
            parts.push((id, &rest[..next.unwrap_or(rest.len())]));
            let Some(at) = next else { return Ok(parts) };
            let mark = &rest[at..];
            let within = mark.find(END).map(|end| (end, &mark[..end]));
            // One that ends only after the next has started has lost its own end.
            let whole = within.filter(|(_, comment)| marker(&comment[MARK.len()..]).is_none());
            let Some((end, comment)) = whole else {
                return Err(usage(format!(
                    "the issue form {:?} has a comment with no {END} at its end: {:?}{ESCAPE}",
                    self.name,
                    mark.lines().next().unwrap_or_default()
                )));
            };
            id = comment
                .strip_prefix(FIELD)
                .map(|named| named.split_once(':').map_or(named, |(id, _)| id).trim());
            if let Some(words) = comment.strip_prefix(WORDS)
                && !self.says(words)
            {
                return Err(usage(format!(
                    "the issue form {:?} has no such text: {:?}{ESCAPE}",
                    self.name,
                    mark.lines().next().unwrap_or_default()
                )));
            }
            rest = &mark[end + END.len()..];
        }
    }

    /// Whether `words`, of a comment, are a text of the form.
    fn says(&self, words: &str) -> bool {
        self.fields.iter().filter(|f| f.on_form).any(|f| match &f.kind {
            Kind::Words(own) => one_line(&within(own)) == one_line(words),
            _ => false,
        })
    }

    /// Ask each field in turn with `ask`, until it is answered right.
    ///
    /// What is answered so far is kept as the form filled in, which `-F` takes: a prompt broken off
    /// does not cost the ones before it.
    pub fn ask(&self, ask: &mut dyn FnMut(&Question<'_>) -> Result<Answer>) -> Result<String> {
        let mut answers = Vec::new();
        for field in &self.fields {
            let mut answer = field.default();
            if field.on_form {
                loop {
                    answer = field.ask(ask)?;
                    match field.problem(&answer) {
                        Some(problem) => support::warn(&problem),
                        None => break,
                    }
                }
            }
            answers.push(answer);
            if !matches!(field.kind, Kind::Words(_)) {
                interact::delivered();
                interact::hold(&self.text(&answers), Whence::Prompt);
            }
        }
        Ok(self.body(&answers))
    }

    /// The body Forgejo's page makes of `answers`.
    fn body(&self, answers: &[Answer]) -> String {
        let mut out = String::new();
        for (field, answer) in self.fields.iter().zip(answers) {
            if !field.id.is_empty() && field.in_content {
                field.render(answer, &mut out);
            }
        }
        out
    }
}

/// What to do about a line of an answer that is read as a comment of the form.
const ESCAPE: &str =
    " (a line of an answer that starts with `<!-- fjo-` needs a backslash before it)";

/// `text` without the byte order mark that some editors start a file with.
fn without_mark(text: &str) -> &str {
    text.trim_start_matches('\u{feff}')
}

/// `text`, of the form, as it can stand in a comment.
fn within(text: &str) -> String {
    text.trim().replace(END, "-- >")
}

/// Whether `line` is a comment of the form behind some backslashes, or none.
fn looks_marked(line: &str) -> bool {
    line.trim_start_matches('\\').starts_with(MARK)
}

/// `answer` with a backslash more in front of each line that would be read as a comment.
fn escaped(answer: &str) -> String {
    let line = |l: &str| if looks_marked(l) { format!("\\{l}") } else { l.to_owned() };
    answer.split_inclusive('\n').map(line).collect()
}

/// `text` with the backslash that [`escaped`] put there taken off.
fn unescaped(text: &str) -> String {
    let line = |l: &str| match l.strip_prefix('\\') {
        Some(rest) if looks_marked(rest) => rest.to_owned(),
        _ => l.to_owned(),
    };
    text.split_inclusive('\n').map(line).collect()
}

/// Where the next comment of the form starts: at the start of a line.
fn marker(text: &str) -> Option<usize> {
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        if line.starts_with(FIELD) || line.starts_with(WORDS) {
            return Some(at);
        }
        at += line.len();
    }
    None
}

impl Field {
    fn of(field: &IssueFormField) -> Self {
        let text = |name: &str| {
            field.attributes.get(name).and_then(Value::as_str).unwrap_or_default().to_owned()
        };
        let on = |of: &std::collections::BTreeMap<String, Value>, name: &str| {
            of.get(name).and_then(Value::as_bool).unwrap_or(false)
        };
        let words = field.r#type == IssueFormFieldType::Markdown;
        let options = || choices(field.attributes.get("options"));
        let kind = match &field.r#type {
            IssueFormFieldType::Input => Kind::Line {
                value: text("value"),
                placeholder: text("placeholder"),
                number: on(&field.validations, "is_number"),
                pattern: field
                    .validations
                    .get("regex")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            },
            IssueFormFieldType::Textarea => Kind::Text {
                value: text("value"),
                placeholder: text("placeholder"),
                render: text("render"),
            },
            IssueFormFieldType::Dropdown => Kind::Pick {
                options: options(),
                many: on(&field.attributes, "multiple"),
                list: on(&field.attributes, "list"),
                default: field
                    .attributes
                    .get("default")
                    .and_then(Value::as_u64)
                    .and_then(|at| usize::try_from(at).ok()),
            },
            IssueFormFieldType::Checkboxes => Kind::Tick(options()),
            _ => Kind::Words(text("value")),
        };
        let shown = |place: IssueFormFieldVisible, unsaid: bool| match field.visible.as_slice() {
            [] => unsaid,
            places => places.contains(&place),
        };
        Self {
            id: field.id.clone(),
            label: text("label"),
            hide_label: words || on(&field.attributes, "hide_label"),
            description: text("description"),
            required: on(&field.validations, "required"),
            on_form: shown(IssueFormFieldVisible::Form, true),
            in_content: shown(IssueFormFieldVisible::Content, !words),
            kind,
        }
    }

    fn choices(&self) -> &[Choice] {
        match &self.kind {
            Kind::Pick { options, .. } | Kind::Tick(options) => options,
            Kind::Words(_) | Kind::Line { .. } | Kind::Text { .. } => &[],
        }
    }

    /// What the page sends for a field nobody touched.
    fn default(&self) -> Answer {
        match &self.kind {
            Kind::Words(_) => Answer::Text(String::new()),
            Kind::Line { value, .. } | Kind::Text { value, .. } => Answer::Text(value.clone()),
            Kind::Pick { default, .. } => Answer::Picked(default.iter().copied().collect()),
            Kind::Tick(_) => Answer::Picked(Vec::new()),
        }
    }

    /// The answer of a field that was emptied.
    fn nothing(&self) -> Answer {
        match self.choices() {
            [] => Answer::Text(String::new()),
            _ => Answer::Picked(Vec::new()),
        }
    }

    /// `(required, a number)`, or nothing.
    fn rules(&self) -> String {
        let mut rules = Vec::new();
        if self.required {
            rules.push("required".to_owned());
        }
        match &self.kind {
            Kind::Line { number, pattern, .. } => {
                if *number {
                    rules.push("a number".to_owned());
                }
                if !pattern.is_empty() {
                    rules.push(format!("matching {pattern}"));
                }
            }
            Kind::Pick { many: false, .. } => rules.push("pick one".to_owned()),
            Kind::Pick { .. } => rules.push("pick any".to_owned()),
            Kind::Words(_) | Kind::Text { .. } | Kind::Tick(_) => {}
        }
        if rules.is_empty() { String::new() } else { format!(" ({})", rules.join(", ")) }
    }

    fn placeholder(&self) -> &str {
        match &self.kind {
            Kind::Line { placeholder, .. } | Kind::Text { placeholder, .. } => placeholder,
            Kind::Words(_) | Kind::Pick { .. } | Kind::Tick(_) => "",
        }
    }

    fn write(&self, answer: &Answer, out: &mut String) {
        if let Kind::Words(words) = &self.kind {
            out.push_str(&format!("{WORDS}\n{}\n{END}\n\n", within(words)));
            return;
        }
        let label = one_line(&self.label);
        out.push_str(&format!(
            "{FIELD}{}: {}",
            self.id,
            within(&format!("{label}{}", self.rules()))
        ));
        let mut more = within(&self.description);
        if !self.placeholder().trim().is_empty() {
            let gap = if more.is_empty() { "" } else { "\n" };
            more = format!("{more}{gap}For example: {}", within(self.placeholder()));
        }
        out.push_str(&if more.is_empty() {
            format!(" {END}\n")
        } else {
            format!("\n{more}\n{END}\n")
        });
        match answer {
            Answer::Text(text) if text.is_empty() => out.push('\n'),
            Answer::Text(text) => out.push_str(&format!("{}\n\n", escaped(text.trim_end()))),
            Answer::Picked(on) => {
                for (i, option) in self.choices().iter().enumerate().filter(|(_, o)| o.on_form) {
                    let mark = if on.contains(&i) { "x" } else { " " };
                    out.push_str(&format!("- [{mark}] {}\n", option.asked()));
                }
                out.push('\n');
            }
        }
    }

    /// The answer in `said`, what is under the field's comment.
    fn parse(&self, said: &str) -> std::result::Result<Answer, String> {
        let choices = self.choices();
        if choices.is_empty() {
            return Ok(Answer::Text(
                unescaped(said.trim_start_matches(['\r', '\n'])).trim().to_owned(),
            ));
        }
        let mut on = Vec::new();
        let mut seen = Vec::new();
        for line in said.lines().map(str::trim).filter(|line| !line.is_empty()) {
            let (ticked, label) = match ["- [x]", "- [X]", "- [ ]"].map(|b| line.strip_prefix(b)) {
                [Some(label), ..] | [_, Some(label), _] => (true, label),
                [.., Some(label)] => (false, label),
                [None, None, None] => {
                    return Err(format!(
                        "{line:?} is not a line `- [x] OPTION` of {:?}",
                        self.label
                    ));
                }
            };
            let label = one_line(label);
            let is = |option: &Choice| label == one_line(&option.label) || label == option.asked();
            let at = choices
                .iter()
                .enumerate()
                .position(|(i, option)| option.on_form && !seen.contains(&i) && is(option))
                .ok_or_else(|| format!("{:?} has no option {label:?}", self.label))?;
            seen.push(at);
            if ticked {
                on.push(at);
            }
        }
        on.sort_unstable();
        Ok(Answer::Picked(on))
    }

    fn ask(&self, ask: &mut dyn FnMut(&Question<'_>) -> Result<Answer>) -> Result<Answer> {
        let shown: Vec<(usize, String)> = self
            .choices()
            .iter()
            .enumerate()
            .filter(|(_, option)| option.on_form)
            .map(|(i, option)| (i, option.asked()))
            .collect();
        let labels = || shown.iter().map(|(_, label)| label.clone());
        let optional = usize::from(!self.required);
        let what = match &self.kind {
            Kind::Words(words) => What::Say(words),
            Kind::Line { value, .. } => What::Line { default: value },
            Kind::Text { value, .. } => What::Text { default: value },
            Kind::Pick { many: false, default, .. } => What::One {
                options: std::iter::once(NONE.to_owned()).take(optional).chain(labels()).collect(),
                start: default.map_or(0, |at| at + optional),
            },
            Kind::Pick { default, .. } => {
                What::Many { options: labels().collect(), on: default.iter().copied().collect() }
            }
            Kind::Tick(_) => What::Many { options: labels().collect(), on: Vec::new() },
        };
        let leaves_none = matches!(what, What::One { .. });
        let example = Some(self.placeholder().trim()).filter(|p| !p.is_empty());
        let help: Vec<String> = Some(one_line(&self.description))
            .filter(|text| !text.is_empty())
            .into_iter()
            .chain(example.map(|p| format!("for example: {}", one_line(p))))
            .collect();
        let question = Question {
            label: format!("{}{}", one_line(&self.label), self.rules()),
            help: (!help.is_empty()).then(|| help.join("; ")),
            what,
        };
        Ok(match ask(&question)? {
            Answer::Text(text) => Answer::Text(text.trim().to_owned()),
            Answer::Picked(at) => {
                let skip = if leaves_none { optional } else { 0 };
                let real = |at: usize| Some(shown.get(at.checked_sub(skip)?)?.0);
                Answer::Picked(at.into_iter().filter_map(real).collect())
            }
        })
    }

    /// Why the page would not take `answer`, if it would not. What a field leaves out is left out
    /// of the issue too, so a field nobody saw has none.
    fn problem(&self, answer: &Answer) -> Option<String> {
        if !self.on_form {
            return None;
        }
        let label = &self.label;
        match (answer, &self.kind) {
            (Answer::Text(text), Kind::Line { number, pattern, .. }) if !text.trim().is_empty() => {
                let text = text.trim();
                if text.contains('\n') {
                    return Some(format!("{label:?} is one line"));
                }
                if *number && !text.parse::<f64>().is_ok_and(f64::is_finite) {
                    return Some(format!("{label:?} is a number, not {text:?}"));
                }
                match matches(pattern, text) {
                    _ if pattern.is_empty() => None,
                    Some(true) => None,
                    Some(false) => Some(format!("{label:?} does not match {pattern}")),
                    None => {
                        support::warn(&format!(
                            "note: {label:?} should match {pattern}, a pattern fjo cannot read, so \
                             the answer was not checked against it"
                        ));
                        None
                    }
                }
            }
            (Answer::Text(text), Kind::Line { .. } | Kind::Text { .. }) => (self.required
                && text.trim().is_empty())
            .then(|| format!("{label:?} has to be filled in")),
            (Answer::Picked(on), Kind::Pick { many, .. }) => match on.len() {
                0 if self.required => Some(format!("{label:?} needs one of its options")),
                2.. if !many => Some(format!("{label:?} takes one of its options")),
                _ => None,
            },
            (Answer::Picked(on), Kind::Tick(options)) => {
                let left = options.iter().enumerate().find(|(i, o)| o.required && !on.contains(i));
                left.map(|(_, option)| format!("{label:?} needs {:?} checked", option.label))
            }
            _ => None,
        }
    }

    fn render(&self, answer: &Answer, out: &mut String) {
        if !self.hide_label {
            out.push_str(&format!("### {}\n\n", self.label));
        }
        match (&self.kind, answer) {
            (Kind::Words(words), _) => out.push_str(&format!("{words}\n")),
            (Kind::Tick(options), Answer::Picked(on)) => {
                for (i, option) in options.iter().enumerate().filter(|(_, o)| o.in_content) {
                    let mark = if on.contains(&i) { "x" } else { " " };
                    out.push_str(&format!("- [{mark}] {}\n", option.label));
                }
            }
            (Kind::Pick { options, list, .. }, Answer::Picked(on)) if !on.is_empty() => {
                let labels: Vec<&str> =
                    on.iter().filter_map(|&i| options.get(i)).map(|o| o.label.as_str()).collect();
                match list {
                    true => labels.iter().for_each(|l| out.push_str(&format!("- {l}\n"))),
                    false => out.push_str(&format!("{}\n", labels.join(", "))),
                }
            }
            (kind, Answer::Text(text)) if !text.trim().is_empty() => match (kind, text.trim()) {
                (Kind::Text { render, .. }, text) if !render.is_empty() => {
                    let fence = fence(text);
                    out.push_str(&format!("{fence}{render}\n{text}\n{fence}\n"));
                }
                (_, text) => out.push_str(&format!("{text}\n")),
            },
            _ => out.push_str("_No response_\n"),
        }
        out.push('\n');
    }
}

fn choices(options: Option<&Value>) -> Vec<Choice> {
    let options = options.and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    options
        .iter()
        .map(|option| {
            // A dropdown's are bare strings.
            let label = option.get("label").unwrap_or(option);
            let places = option.get("visible").and_then(Value::as_array);
            let shown = |place| places.is_none_or(|all| all.iter().any(|p| p == place));
            Choice {
                label: label.as_str().unwrap_or_default().to_owned(),
                required: option.get("required").and_then(Value::as_bool).unwrap_or(false),
                on_form: shown("form"),
                in_content: shown("content"),
            }
        })
        .collect()
}

/// A code fence longer than any that a line of `text` starts with.
fn fence(text: &str) -> String {
    let run = |line: &str| line.len() - line.trim_start_matches('`').len();
    let longest = text.lines().map(run).filter(|n| *n >= 3).max();
    "`".repeat(longest.map_or(3, |n| n + 1))
}

/// Whether the whole of `text` is what `pattern` says; `None` for a pattern that cannot be read here.
/// A browser reads some of those, with a look ahead for one.
fn matches(pattern: &str, text: &str) -> Option<bool> {
    let test = r#". as $it | $it.text | test("^(?:" + $it.pattern + ")$")"#;
    let input = serde_json::json!({ "text": text, "pattern": pattern });
    crate::output::Filter::compile(test)
        .and_then(|filter| filter.run(&input))
        .ok()
        .map(|said| said != [Value::Bool(false)])
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn form(body: serde_json::Value) -> Form {
        let template = json!({"name": "Bug", "file_name": "bug.yaml", "body": body});
        Form::of(&serde_json::from_value(template).expect("a template")).expect("a form")
    }

    /// The template of Forgejo's own `TestRenderToMarkdown`, as its API lists it.
    fn forgejos() -> Form {
        let three = ["Option 1 of dropdown", "Option 2 of dropdown", "Option 3 of dropdown"];
        form(json!([
            {"type": "markdown", "id": "id1", "visible": ["form"],
             "attributes": {"value": "Value of the markdown shown in form"}},
            {"type": "markdown", "id": "id2", "visible": ["content"],
             "attributes": {"value": "Value of the markdown shown in created issue"}},
            {"type": "textarea", "id": "id3", "validations": {"required": true}, "attributes": {
                "label": "Label of textarea", "description": "Description of textarea",
                "placeholder": "Placeholder of textarea", "value": "Value of textarea",
                "render": "bash"}},
            {"type": "input", "id": "id4", "validations": {"required": true}, "attributes": {
                "label": "Label of input", "value": "Value of input", "hide_label": true}},
            {"type": "dropdown", "id": "id5", "validations": {"required": true}, "attributes": {
                "label": "Label of dropdown (one line)", "multiple": true, "options": three}},
            {"type": "dropdown", "id": "id6", "validations": {"required": true}, "attributes": {
                "label": "Label of dropdown (list)", "multiple": true, "list": true,
                "options": three}},
            {"type": "checkboxes", "id": "id7", "attributes": {
                "label": "Label of checkboxes", "options": [
                    {"label": "Option 1 of checkboxes", "required": true},
                    {"label": "Option 2 of checkboxes", "required": false},
                    {"label": "Option 3 of checkboxes", "required": true, "visible": ["form"]},
                    {"label": "Hidden Option of checkboxes", "visible": ["content"]}]}},
        ]))
    }

    /// The body Forgejo's test expects of it.
    const FORGEJOS: &str = "Value of the markdown shown in created issue

### Label of textarea

```bash
Value of id3
```

Value of id4

### Label of dropdown (one line)

Option 1 of dropdown, Option 2 of dropdown

### Label of dropdown (list)

- Option 2 of dropdown
- Option 3 of dropdown

### Label of checkboxes

- [x] Option 1 of checkboxes
- [ ] Option 2 of checkboxes
- [ ] Hidden Option of checkboxes

";

    /// Bug this prevents: an issue that whatever reads the headings of the form cannot read,
    /// because it is not as Forgejo's page writes it.
    #[test]
    fn the_body_is_the_one_forgejos_page_makes() {
        let blank = forgejos().blank();
        assert!(!blank.contains("Hidden Option") && !blank.contains("in created issue"), "{blank}");
        let (first, second) = blank.split_once("fjo-field id6").expect("the second dropdown");
        let tick = |text: &str, option: &str| {
            text.replace(&format!("- [ ] {option}"), &format!("- [x] {option}"))
        };
        let first = tick(&tick(first, "Option 1 of dropdown"), "Option 2 of dropdown");
        let second = tick(&tick(second, "Option 2 of dropdown"), "Option 3 of dropdown");
        let second = tick(&tick(&second, "Option 1 of checkboxes"), "Option 3 of checkboxes");
        let filled = format!("{first}fjo-field id6{second}")
            .replace("\nValue of textarea", "\nValue of id3")
            .replace("\nValue of input", "\nValue of id4");
        assert_eq!(forgejos().read(&filled).unwrap(), FORGEJOS);
        assert_eq!(forgejos().read(&filled.replace('\n', "\r\n")).unwrap(), FORGEJOS);
    }

    /// The same from the prompts, which are asked for what the page shows and nothing else.
    #[test]
    fn the_prompts_make_the_same_body() {
        let answers = [
            Answer::Text(String::new()),
            Answer::Text("Value of id3\n".into()),
            Answer::Text("Value of id4".into()),
            // Refused: it is required.
            Answer::Picked(vec![]),
            Answer::Picked(vec![0, 1]),
            Answer::Picked(vec![1, 2]),
            // Refused: the third is required.
            Answer::Picked(vec![0]),
            Answer::Picked(vec![0, 2]),
        ];
        let (mut left, mut asked) = (answers.into_iter(), Vec::new());
        let body = forgejos().ask(&mut |q| {
            asked.push(q.label.clone());
            Ok(left.next().expect("no more is asked"))
        });
        assert_eq!(body.unwrap(), FORGEJOS);
        assert_eq!((left.next(), asked.len()), (None, 8), "{asked:?}");
        assert_eq!(asked[1], "Label of textarea (required)");
        interact::delivered();
    }

    /// A dropdown that may be left alone starts on its default, and `(none)` is no option of it.
    #[test]
    fn a_dropdown_is_asked_with_a_way_to_leave_it() {
        let options = json!({"label": "L", "options": ["a", "b"], "default": 1});
        let one = form(json!([{"type": "dropdown", "id": "x", "attributes": options}]));
        let with = |pick: usize| {
            let said = one.ask(&mut |q| {
                let What::One { options, start } = &q.what else { panic!("one of its options") };
                assert_eq!((options.join(","), *start), ("(none),a,b".to_owned(), 2));
                Ok(Answer::Picked(vec![pick]))
            });
            interact::delivered();
            said.unwrap()
        };
        assert_eq!(with(2), "### L\n\nb\n\n");
        assert_eq!(with(0), "### L\n\n_No response_\n\n");
        assert!(one.blank().contains("- [ ] a\n- [x] b\n"), "{}", one.blank());
    }

    /// Every way a form is not filled in right, all said at once.
    #[test]
    fn what_the_page_would_not_take_is_refused() {
        let f = form(json!([
            {"type": "input", "id": "n", "validations": {"is_number": true},
             "attributes": {"label": "Number"}},
            {"type": "input", "id": "v", "validations": {"regex": "v[0-9]+"},
             "attributes": {"label": "Version"}},
            {"type": "textarea", "id": "t", "validations": {"required": true},
             "attributes": {"label": "Text"}},
            {"type": "dropdown", "id": "d", "attributes": {"label": "One", "options": ["a", "b"]}},
            {"type": "checkboxes", "id": "c",
             "attributes": {"label": "Box", "options": [{"label": "I agree", "required": true}]}},
        ]));
        let e = f.read(
            "stray\n<!-- fjo-field n: x -->\nten\n<!-- fjo-field v: x -->\nxv1\n\
             <!-- fjo-field d: x -->\n- [x] a\n- [x] b\n<!-- fjo-field zz: x -->\nlost\n",
        );
        let said = e.unwrap_err().to_string();
        for part in [
            "\"stray\" is not under any field",
            "\"Number\" is a number, not \"ten\"",
            "\"Version\" does not match v[0-9]+",
            "\"Text\" has to be filled in",
            "\"One\" takes one of its options",
            "\"Box\" needs \"I agree\" checked",
            "no field \"zz\"",
        ] {
            assert!(said.contains(part), "{part}: {said}");
        }
        let ok = "<!-- fjo-field v: x -->\nv12\n<!-- fjo-field t: x -->\nx\n\
                  <!-- fjo-field c: x -->\n- [X] I agree (required)\n";
        assert!(f.read(ok).unwrap().contains("### Version\n\nv12\n\n### Text\n\nx\n\n"));
        let unknown = ok.replace("I agree (required)", "I do not");
        assert!(f.read(&unknown).unwrap_err().to_string().contains("no option \"I do not\""));
        assert!(f.read("<!-- fjo-field v: x").unwrap_err().to_string().contains("no -->"));
    }

    /// Bug this prevents: a description that ends the comment it is in, and becomes an answer.
    #[test]
    fn what_the_form_says_never_becomes_an_answer() {
        let f = form(json!([
            {"type": "markdown", "id": "0", "attributes": {"value": "Thanks!\n<!-- hi --> there"}},
            {"type": "textarea", "id": "t", "attributes": {
                "label": "What -->", "description": "Read --> this\nfirst", "placeholder": "a\nb"}},
        ]));
        assert_eq!(f.read(&f.blank()).unwrap(), "### What -->\n\n_No response_\n\n");
        let text = f.blank() + "<!-- mine -->\nyes";
        assert_eq!(f.read(&text).unwrap(), "### What -->\n\n<!-- mine -->\nyes\n\n");
    }

    /// Bug this prevents: an answer cut off at a line that reads as a comment of the form, with
    /// exit 0, and the field after it gone with the rest.
    #[test]
    fn a_line_of_an_answer_that_reads_as_a_comment_is_kept_or_refused() {
        let f = form(json!([
            {"type": "markdown", "id": "0", "attributes": {"value": "Thanks!"}},
            {"type": "textarea", "id": "log", "attributes": {"label": "Log"}},
            {"type": "input", "id": "v", "attributes": {"label": "Version"}},
        ]));
        for (line, says) in [
            ("<!-- fjo-field a: X (required, matching v[0-9]", "no --> at its end"),
            ("<!-- fjo-field a: X -->", "no field \"a\""),
            ("<!-- fjo-text mine -->", "no such text"),
        ] {
            let answer = format!("I ran it and got:\n{line}");
            let text = |line: &str| {
                f.blank().replace("Log -->\n", &format!("Log -->\nI ran it and got:\n{line}\n"))
            };
            let said = f.read(&text(line)).unwrap_err().to_string();
            assert!(said.contains(says) && said.contains("needs a backslash"), "{said}");
            // As the error says, and as the form is written with the answer in it.
            let body = format!("### Log\n\n{answer}\n\n### Version\n\n_No response_\n\n");
            assert_eq!(f.read(&text(&format!("\\{line}"))).unwrap(), body);
            let given = [Answer::Text(String::new()), Answer::Text(answer)];
            assert_eq!(f.read(&f.text(&given)).unwrap(), body);
        }
        // A backslash that was there stays.
        let given = [Answer::Text(String::new()), Answer::Text("\\<!-- fjo-text -->".into())];
        assert!(f.read(&f.text(&given)).unwrap().contains("\n\\<!-- fjo-text -->\n"));
    }

    /// Bug this prevents: the answer to a field called `1` taken for one to the text of the form
    /// that Forgejo gives that number, and lost.
    #[test]
    fn a_field_is_told_from_a_text_of_the_same_id() {
        let f = form(json!([
            {"type": "markdown", "id": "1", "attributes": {"value": "Thanks!"}},
            {"type": "input", "id": "1", "attributes": {"label": "One"}},
        ]));
        let text = f.blank().replace("One -->\n", "One -->\nhere\n");
        assert_eq!(f.read(&text).unwrap(), "### One\n\nhere\n\n");
        // Some editors start a file with a byte order mark.
        assert_eq!(f.read(&format!("\u{feff}{text}")).unwrap(), "### One\n\nhere\n\n");
    }

    #[test]
    fn a_fence_is_longer_than_any_in_the_text() {
        assert_eq!(fence("a\n`text`"), "```");
        assert_eq!(fence("a\n```go\ntext\n```"), "````");
        assert_eq!(fence("a`````b"), "```");
    }

    /// A pattern no browser could read stops nobody there either.
    #[test]
    fn a_pattern_is_for_the_whole_answer() {
        assert_eq!((matches("a|b", "b"), matches("a|b", "ab")), (Some(true), Some(false)));
        assert_eq!((matches("(", "anything"), matches("(?!foo).*", "foobar")), (None, None));
    }
}
