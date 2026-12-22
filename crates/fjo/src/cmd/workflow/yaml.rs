//! Just enough YAML to read a workflow file's shape.
//!
//! # Why a hand-rolled scanner and not a YAML crate
//!
//! `fjo` has no YAML dependency, and adding one to answer three questions about a file the
//! *server* also parses would be a poor trade — a workflow's authority is Forgejo's own parser,
//! not ours. What this module extracts is used for **description only**: the workflow's display
//! name, whether it can be dispatched (and with which inputs), and which runner labels its jobs
//! ask for. No value read here is ever sent: `workflow run` uses the input *names*, types and
//! options to ask and to check, and whether an input *declares* a default to leave it to the
//! server, never the default's text.
//!
//! The scanner is therefore deliberately shallow and its limits are known:
//!
//! * indentation-based nesting only — no anchors, aliases or merge keys; a multi-line scalar
//!   (a block, or a quoted or plain value that goes on) is skipped, never read as keys;
//! * inline flow sequences (`[a, b]`) are understood, flow *mappings* (`{a: 1}`) are not;
//! * a `#` outside quotes starts a comment.
//!
//! Every one of those limits is safe in the "description only" role. Refusing a dispatch is more
//! than that, so [`Parsed::on_understood`] says whether `on:` was read without meeting one of them;
//! what it was not is left to the server. If this ever gains a job that changes what is *sent*, it
//! needs a real parser instead.

/// One `workflow_dispatch` input, as declared in the file.
///
/// `kind` is Forgejo's/GitHub's input type: `string` (the default), `boolean`, `number`, or
/// `choice` — and `choice` is the one that matters, because its legal values are only knowable
/// from `options`, which is why they are kept.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Input {
    pub name: String,
    pub kind: String,
    pub description: String,
    /// The default as shown (`workflow view`), when its line holds all of it; empty for a block
    /// scalar, a value with escapes, or one that goes on past its line. Never sent.
    pub default: String,
    /// The file declares a default, readable here or not: the server applies it to an input
    /// left out, so such an input is neither asked for nor missing.
    pub default_declared: bool,
    pub required: bool,
    pub options: Vec<String>,
}

impl Input {
    /// The type as it should be shown, defaulting the way the Actions schema does.
    pub(crate) fn kind_or_default(&self) -> &str {
        if self.kind.is_empty() { "string" } else { &self.kind }
    }

    /// The only values it takes, or none when it takes any: `options` mean something to Forgejo
    /// for the type `choice` alone.
    pub(crate) fn choices(&self) -> &[String] {
        if self.kind == "choice" { &self.options } else { &[] }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Parsed {
    /// The `name:` at the top of the file. Absent means Forgejo falls back to the file name.
    pub name: Option<String>,
    /// The events under `on:`, in file order.
    pub events: Vec<String>,
    /// `Some` when `workflow_dispatch` is declared — i.e. when `fjo workflow run` can start it.
    pub dispatch: Option<Vec<Input>>,
    /// Every `runs-on:` label in the file, deduplicated. The labels a runner must carry.
    pub runs_on: Vec<String>,
    /// Job ids, in file order.
    pub jobs: Vec<String>,
    /// Whether `on:`, its dispatch inputs included, holds nothing this scanner cannot read, so
    /// that what is missing from [`Parsed::dispatch`] is missing from the file.
    pub on_understood: bool,
}

impl Parsed {
    /// Whether the file declares `workflow_dispatch`; `None` when that cannot be told.
    pub(crate) fn dispatchable(&self) -> Option<bool> {
        match self.dispatch {
            Some(_) => Some(true),
            None => self.on_understood.then_some(false),
        }
    }

    /// The name to show: the declared one, or the file's stem, which is what Forgejo shows too.
    pub(crate) fn display_name(&self, path: &str) -> String {
        match &self.name {
            Some(n) if !n.is_empty() => n.clone(),
            _ => path.rsplit('/').next().unwrap_or(path).to_owned(),
        }
    }
}

/// One significant line: its indentation, and its key/value or sequence item.
struct Line<'a> {
    indent: usize,
    key: Option<&'a str>,
    value: &'a str,
    item: Option<&'a str>,
}

pub(crate) fn parse(source: &str) -> Parsed {
    let mut out = Parsed { on_understood: on_is_plain(source), ..Parsed::default() };
    let lines: Vec<Line<'_>> = source.lines().filter_map(split_line).collect();

    // Indentation of the block we are inside, or `None` when we are not inside it. A block ends
    // at the first line indented no deeper than the key that opened it.
    let mut on_at: Option<usize> = None;
    let mut jobs_at: Option<usize> = None;
    let mut dispatch_at: Option<usize> = None;
    let mut dispatch_child_at: Option<usize> = None;
    let mut inputs_at: Option<usize> = None;
    let mut input_at: Option<usize> = None;
    let mut options_at: Option<usize> = None;
    let mut runs_on_at: Option<usize> = None;
    let mut on_child_at: Option<usize> = None;
    let mut text: Option<TextUnder<'_>> = None;

    for line in &lines {
        if swallowed(&mut text, line, &mut out) {
            continue;
        }
        // Close every block this line has dedented out of. A single line can close several.
        for block in [
            &mut on_child_at,
            &mut input_at,
            &mut inputs_at,
            &mut dispatch_child_at,
            &mut dispatch_at,
            &mut jobs_at,
        ] {
            if block.is_some_and(|at| line.indent <= at) {
                *block = None;
            }
        }
        // A list may stand at the indentation of the key it is under.
        for block in [&mut options_at, &mut runs_on_at, &mut on_at] {
            if block.is_some_and(|at| line.indent < at || line.indent == at && line.item.is_none())
            {
                *block = None;
            }
        }

        if let (Some(key), None) = (line.key, line.item) {
            match (line.indent, key) {
                (0, "name") => out.name = Some(scalar(line.value).to_owned()),
                (0, "on") => {
                    on_at = Some(0);
                    // `on: push` and `on: [push, workflow_dispatch]` put the events on one line.
                    for e in inline_list(line.value) {
                        out.events.push(e.clone());
                        if e == "workflow_dispatch" {
                            out.dispatch = Some(Vec::new());
                        }
                    }
                }
                (0, "jobs") => jobs_at = Some(0),
                (0, _) => {}
                _ => {}
            }
        }

        // `runs-on:` is read wherever it appears: a matrix or a reusable-workflow shape can nest
        // it deeper than a plain job, and every occurrence is a label a runner must carry.
        // Below `on:` it is the name of an input.
        if line.key == Some("runs-on") && on_at.is_none() {
            push_labels(&mut out.runs_on, inline_list(line.value));
            // `runs-on:` with nothing after it opens a block sequence whose items follow.
            runs_on_at = line.value.is_empty().then_some(line.indent);
        } else if let (Some(at), Some(item)) = (runs_on_at, line.item)
            && line.indent >= at
        {
            push_labels(&mut out.runs_on, vec![scalar(item).to_owned()]);
            continue;
        }

        // ---------------------------------------------------------------- the `on:` subtree
        //
        // Only the *first* level below `on:` names events: `push:` is an event, the `branches:`
        // under it is not, and neither is anything under `workflow_dispatch:`.
        if on_at.is_some() && (line.indent > 0 || line.item.is_some()) {
            let level = *on_child_at.get_or_insert(line.indent);
            if line.indent == level
                && let Some(name) =
                    line.key.map(str::to_owned).or_else(|| line.item.map(|i| scalar(i).to_owned()))
            {
                if name == "workflow_dispatch" {
                    out.dispatch = Some(Vec::new());
                    dispatch_at = Some(line.indent);
                }
                push_labels(&mut out.events, vec![name]);
            }
        }

        // ------------------------------------------------------- the dispatch inputs subtree
        //
        // Only the first level below `workflow_dispatch:` holds its `inputs:`; one may have that name.
        if let (Some(d_at), Some(key)) = (dispatch_at, line.key)
            && line.indent > d_at
            && line.indent == *dispatch_child_at.get_or_insert(line.indent)
            && key == "inputs"
        {
            inputs_at = Some(line.indent);
            continue;
        }
        if let Some(i_at) = inputs_at
            && line.indent > i_at
        {
            let inputs = out.dispatch.get_or_insert_with(Vec::new);
            // The first level below `inputs:` names the inputs; anything deeper describes one.
            let name_level = *input_at.get_or_insert(line.indent);
            if line.indent == name_level {
                if let Some(key) = line.key {
                    inputs.push(Input { name: key.to_owned(), ..Input::default() });
                    options_at = None;
                }
                continue;
            }
            if let Some(current) = inputs.last_mut() {
                read_field(current, line, &mut options_at, &mut text);
            }
            continue;
        }

        // ------------------------------------------------------------------------- the jobs
        if let (Some(j_at), Some(key)) = (jobs_at, line.key)
            && line.indent == j_at + indent_step(&lines, j_at)
        {
            out.jobs.push(key.to_owned());
        }
    }
    out
}

/// Whether the one `on:` of the file is written with nothing [`parse`] cannot read: no flow map, no
/// anchor, alias, tag or merge, no list over several lines. Only the names of the events and what is
/// under `workflow_dispatch` count, and of an input not its description nor its default's text.
/// When in doubt, no.
fn on_is_plain(source: &str) -> bool {
    let mut seen = false;
    let mut inside = false;
    // The indentation of the events, and of `workflow_dispatch` while inside it.
    let mut events: Option<usize> = None;
    let mut dispatch: Option<Dispatch> = None;
    // The key whose value the lines below, indented deeper than this, go on with.
    let mut going_on: Option<(usize, &str)> = None;
    for (n, raw) in source.lines().enumerate() {
        let Some(line) = split_line(raw) else { continue };
        let marker = end_trimmed(raw);
        if n > 0 && (marker == "..." || marker == "---" && seen) {
            return false;
        }
        if let Some((column, key)) = going_on {
            if line.indent > column {
                if dispatch.is_some() && !free_text(key) {
                    return false;
                }
                continue;
            }
            going_on = None;
        }
        if line.indent == 0 && line.item.is_none() {
            inside = line.key == Some("on");
            (events, dispatch) = (None, None);
            if inside && (seen || !plain(line.value)) {
                return false;
            }
            seen |= inside;
            continue;
        }
        if !inside {
            continue;
        }
        if raw.trim_start_matches(' ').starts_with('\t') {
            return false;
        }
        if dispatch.as_ref().is_some_and(|d| line.indent <= d.at) {
            dispatch = None;
        }
        let event = *events.get_or_insert(line.indent) == line.indent;
        if !(event || dispatch.is_some()) {
            continue;
        }
        if !plain_line(&line, raw) || dispatch.as_mut().is_some_and(|d| !d.holds(&line)) {
            return false;
        }
        if let (Some(key), None) = (line.key, line.item) {
            if event && key == "workflow_dispatch" {
                dispatch = Some(Dispatch { at: line.indent, ..Dispatch::default() });
            }
            if !line.value.is_empty() {
                going_on = Some((line.indent, key));
            }
        }
    }
    seen
}

/// Where a line stands below `workflow_dispatch`: its keys, below `inputs` the names, below a name
/// its fields, and below `options` a list. The depths are those of the first line of each.
#[derive(Debug, Default)]
struct Dispatch {
    /// The indentation of `workflow_dispatch` itself.
    at: usize,
    key: Option<usize>,
    in_inputs: bool,
    name: Option<usize>,
    field: Option<usize>,
    in_options: bool,
    item: Option<usize>,
}

impl Dispatch {
    /// Whether `line` is in a place this scanner reads. What is below any other key is not: whether
    /// Forgejo reads it, or what it makes of the file then, is not known here.
    fn holds(&mut self, line: &Line<'_>) -> bool {
        if line.item.is_some() {
            return self.in_options
                && self.field.is_some_and(|at| line.indent >= at)
                && line.indent == *self.item.get_or_insert(line.indent);
        }
        let empty = matches!(line.value, "" | "{}");
        if line.indent <= *self.key.get_or_insert(line.indent) {
            self.in_inputs = line.key == Some("inputs");
            (self.name, self.field, self.in_options) = (None, None, false);
            return self.key == Some(line.indent) && (empty || !self.in_inputs);
        }
        if !self.in_inputs {
            return false;
        }
        if line.indent <= *self.name.get_or_insert(line.indent) {
            (self.field, self.in_options) = (None, false);
            return self.name == Some(line.indent) && empty;
        }
        self.in_options = line.key == Some("options") && line.value.is_empty();
        self.item = None;
        line.indent == *self.field.get_or_insert(line.indent)
    }
}

/// Fields of an input whose text decides nothing.
fn free_text(key: &str) -> bool {
    matches!(key, "description" | "default" | "deprecationMessage")
}

/// Whether [`parse`] reads this line, of an event or of what is under `workflow_dispatch`, as YAML
/// does.
fn plain_line(line: &Line<'_>, raw: &str) -> bool {
    let content = strip_comment(raw.trim_start_matches(BLANK));
    if let Some(item) = line.item {
        // `- a: b` is a map, where a name or an option was expected; `- a:b` is one word.
        return !item.contains(": ") && !item.ends_with(':') && plain(item);
    }
    let Some(key) = line.key else { return false };
    let Some((written, after)) = content.split_once(':') else { return false };
    let named = plain(written) && !written.starts_with('[') && !matches!(key, "<<" | "?");
    let apart = after.is_empty() || after.starts_with(' ');
    let value = match key {
        _ if free_text(key) => true,
        "required" => matches!(line.value, "true" | "false"),
        _ => plain(line.value),
    };
    named && apart && value
}

/// Whether `value` is nothing, `{}`, a scalar on one line, or a list of those on one line.
fn plain(value: &str) -> bool {
    let word = |v: &str| {
        !v.starts_with(['{', '[', ']', '}', '&', '*', '!', '|', '>', '%', '@', '`', '?', ','])
            && !(v == "-" || v.starts_with("- "))
            && readable(v).is_some()
    };
    let v = trimmed(value);
    match v.strip_prefix('[') {
        Some(rest) => {
            rest.strip_suffix(']').is_some_and(|all| all.split(',').all(|p| word(trimmed(p))))
        }
        None => v.is_empty() || v == "{}" || word(v),
    }
}

fn push_labels(into: &mut Vec<String>, labels: Vec<String>) {
    for l in labels {
        if !l.is_empty() && !into.contains(&l) {
            into.push(l);
        }
    }
}

/// The indentation step used just below `at`, so job ids are recognised whether the file is
/// indented by two spaces or by four.
fn indent_step(lines: &[Line<'_>], at: usize) -> usize {
    lines.iter().find(|l| l.indent > at).map(|l| l.indent - at).unwrap_or(2)
}

/// Split one line into indent plus key/value or sequence item, or `None` when it is blank or a
/// comment.
fn split_line(raw: &str) -> Option<Line<'_>> {
    let indent = raw.len() - raw.trim_start_matches(BLANK).len();
    let content = strip_comment(raw.trim_start_matches(BLANK));
    if content.is_empty() {
        return None;
    }
    if let Some(item) = content.strip_prefix("- ").or_else(|| content.strip_prefix('-')) {
        let item = trimmed(item);
        // `- key: value` is both an item and a mapping; the key half is what callers want.
        if let Some((k, v)) = split_key(item) {
            return Some(Line { indent, key: Some(k), value: v, item: Some(item) });
        }
        return Some(Line { indent, key: None, value: "", item: Some(item) });
    }
    match split_key(content) {
        Some((k, v)) => Some(Line { indent, key: Some(k), value: v, item: None }),
        None => Some(Line { indent, key: None, value: content, item: None }),
    }
}

/// `key: value`, with the key unquoted. Quoted keys matter: YAML 1.1 reads a bare `on` as a
/// boolean, so careful authors write `"on":` — and a scanner that missed it would report every
/// such workflow as having no triggers.
fn split_key(content: &str) -> Option<(&str, &str)> {
    let (key, value) = content.split_once(':')?;
    let key = trimmed(key).trim_matches('"').trim_matches('\'');
    if key.is_empty() || key.contains(' ') && !key.contains('-') {
        // `foo bar: x` is not a key we understand; treat the line as opaque rather than
        // inventing a key with a space in it.
        return None;
    }
    Some((key, trimmed(value)))
}

/// `s` without the comment at its end. A quote opens a string only where a value or a key starts:
/// in `it's` and `5" wide` it is a letter.
fn strip_comment(s: &str) -> &str {
    let bytes = s.as_bytes();
    let blank = |i: usize| bytes.get(i).is_none_or(|b| matches!(b, b' ' | b'\t'));
    let mut quote: Option<u8> = None;
    let mut starts = true;
    // How many `[` and `{` are open, in which a `,` ends a value.
    let mut flow = 0usize;
    let mut i = 0;
    while let Some(b) = bytes.get(i) {
        match (quote, *b) {
            // `\"` and `''` are a quote within the string.
            (Some(b'"'), b'\\') => i += 1,
            (Some(b'\''), b'\'') if bytes.get(i + 1) == Some(&b'\'') => i += 1,
            (Some(q), b) if q == b => quote = None,
            (Some(_), _) | (None, b' ' | b'\t') => {}
            // A `#` only starts a comment at the start of the line or after whitespace, which is
            // what keeps `url: http://x/#frag` intact.
            (None, b'#') if i == 0 || blank(i - 1) => return end_trimmed(&s[..i]),
            (None, b @ (b'"' | b'\'')) if starts => {
                quote = Some(b);
                starts = false;
            }
            (None, b'[' | b'{') if starts => flow += 1,
            (None, b']' | b'}') => {
                flow = flow.saturating_sub(1);
                starts = false;
            }
            (None, b',') => starts = flow > 0,
            (None, b':') => starts = blank(i + 1),
            (None, b'-') => starts = starts && blank(i + 1),
            (None, _) => starts = false,
        }
        i += 1;
    }
    end_trimmed(s)
}

/// What YAML calls white space, which a no-break space is not.
const BLANK: [char; 2] = [' ', '\t'];

fn trimmed(s: &str) -> &str {
    s.trim_matches(BLANK)
}

fn end_trimmed(s: &str) -> &str {
    s.trim_end_matches(BLANK)
}

/// Where the text of a value written on its key's line goes on (`name: CI`, `description: |`,
/// `default: "a`): a line indented deeper than `column` (the key's, after `- ` on a list item)
/// is that value continuing — a block scalar's text, a quoted or plain scalar's next line —
/// never a key, however much it looks like `default: x` or `runs-on: y`. `owner` is the input
/// field the text belongs to, if any.
#[derive(Debug, Clone, Copy)]
struct TextUnder<'a> {
    column: usize,
    owner: Option<&'a str>,
}

/// Whether `line` is the text of the value `text` opened, and so read no further. A field that
/// owns it is cleared: what its own line held was only the start. Otherwise, `text` is moved on
/// to the value this line opens, if any.
fn swallowed<'a>(text: &mut Option<TextUnder<'a>>, line: &Line<'a>, out: &mut Parsed) -> bool {
    if let Some(open) = *text {
        if line.indent > open.column {
            let current = out.dispatch.as_mut().and_then(|inputs| inputs.last_mut());
            if let Some(current) = current {
                match open.owner {
                    // The default's value, below a bare `default:`, or going on from its line:
                    // declared, but not shown.
                    Some("default") => {
                        current.default.clear();
                        current.default_declared = true;
                    }
                    Some("description") => current.description.clear(),
                    _ => {}
                }
            }
            return true;
        }
        *text = None;
    }
    if line.key.is_some() && !line.value.is_empty() {
        let column = if line.item.is_some() { line.indent + 2 } else { line.indent };
        *text = Some(TextUnder { column, owner: None });
    }
    false
}

/// One line describing the input `current`: its type, description, default, whether it is
/// required, or one of its options.
fn read_field<'a>(
    current: &mut Input,
    line: &Line<'a>,
    options_at: &mut Option<usize>,
    text: &mut Option<TextUnder<'a>>,
) {
    if let Some(item) = line.item
        && options_at.is_some()
    {
        current.options.push(scalar(item).to_owned());
        return;
    }
    match line.key {
        Some("type") => current.kind = scalar(line.value).to_owned(),
        // Each also owns what is indented under it, which may be its value (`default:` with
        // `"prod"` on the next line).
        Some(key @ ("description" | "default")) => {
            let shown = readable(line.value).unwrap_or_default().to_owned();
            if key == "default" {
                current.default = shown;
                // A bare `default:` and an unquoted null are YAML's null, no default at all,
                // unless the value is indented below the key (see `swallowed`).
                current.default_declared =
                    !matches!(line.value, "" | "~" | "null" | "Null" | "NULL");
            } else {
                current.description = shown;
            }
            *text = Some(TextUnder { column: line.indent, owner: Some(key) });
        }
        Some("required") => current.required = scalar(line.value) == "true",
        Some("options") => {
            *options_at = Some(line.indent);
            current.options.extend(inline_list(line.value));
        }
        _ => {}
    }
}

/// Whether `value` opens a block scalar (`|`, `>-`, `|2`, …), whose text is on the lines below.
fn opens_block(value: &str) -> bool {
    let v = trimmed(value);
    (v.starts_with('|') || v.starts_with('>'))
        && v[1..].chars().all(|c| matches!(c, '-' | '+' | '0'..='9'))
}

/// A scalar this line scanner reads faithfully, its quotes removed; `None` for a block scalar,
/// a quoted one holding escapes, or a quoted one that goes on past its line.
fn readable(value: &str) -> Option<&str> {
    let v = trimmed(value);
    let block = opens_block(v);
    let unclosed =
        (v.starts_with('"') || v.starts_with('\'')) && (v.len() < 2 || !v.ends_with(&v[..1]));
    let escaped = (v.starts_with('"') && v.contains('\\'))
        || (v.starts_with('\'') && v[1..].strip_suffix('\'').unwrap_or(&v[1..]).contains("''"));
    (!block && !escaped && !unclosed).then(|| scalar(v))
}

/// A scalar with its quotes removed.
fn scalar(value: &str) -> &str {
    let v = trimmed(value);
    if v.len() >= 2
        && (v.starts_with('"') && v.ends_with('"') || v.starts_with('\'') && v.ends_with('\''))
    {
        return &v[1..v.len() - 1];
    }
    v
}

/// A value that may be a scalar, or an inline flow sequence `[a, b]`.
fn inline_list(value: &str) -> Vec<String> {
    let v = trimmed(value);
    if v.is_empty() {
        return Vec::new();
    }
    if let Some(inner) = v.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return inner.split(',').map(|p| scalar(p).to_owned()).filter(|p| !p.is_empty()).collect();
    }
    vec![scalar(v).to_owned()]
}

#[cfg(test)]
mod tests {
    use super::*;

    const CI: &str = r#"
# A comment that must not become a key
name: CI
on:
  push:
    branches: [main]
  workflow_dispatch:
    inputs:
      environment:
        description: 'Where to deploy'
        required: true
        type: choice
        options:
          - staging
          - production
      verbose:
        type: boolean
        default: false
jobs:
  build:
    runs-on: docker
    steps:
      - run: echo hi
  package:
    runs-on: [self-hosted, arm64]
"#;

    /// Bug this prevents: `default:` with nothing after it and nothing indented below, which
    /// YAML reads as no default (null), counted as a declared default, so a required input
    /// the dispatch then lacked was never asked for.
    #[test]
    fn a_bare_default_key_declares_no_default() {
        let p = parse(
            "on:\n  workflow_dispatch:\n    inputs:\n      bare:\n        default:\n        required: true\n      commented:\n        default: # none\n      below:\n        default:\n          prod\n",
        );
        let inputs = p.dispatch.unwrap();
        let by = |n: &str| inputs.iter().find(|i| i.name == n).unwrap();
        assert!(!by("bare").default_declared, "{:?}", by("bare"));
        assert!(by("bare").required);
        assert!(!by("commented").default_declared, "{:?}", by("commented"));
        assert!(by("below").default_declared, "{:?}", by("below"));
    }

    /// YAML's spellings of null are no default either; quoted, they are the text.
    #[test]
    fn a_null_default_declares_no_default() {
        let p = parse(
            "on:\n  workflow_dispatch:\n    inputs:\n      tilde:\n        default: ~\n      lower:\n        default: null\n      title:\n        default: Null\n      upper:\n        default: NULL # none\n      quoted:\n        default: \"null\"\n      word:\n        default: nullable\n",
        );
        let inputs = p.dispatch.unwrap();
        let by = |n: &str| inputs.iter().find(|i| i.name == n).unwrap();
        for none in ["tilde", "lower", "title", "upper"] {
            assert!(!by(none).default_declared, "{:?}", by(none));
        }
        assert!(by("quoted").default_declared);
        assert_eq!(by("quoted").default, "null");
        assert!(by("word").default_declared);
    }

    /// Bug this prevents: `default: |` read as the default `|`, which a prompt then pre-filled
    /// and Enter sent in place of the file's real text.
    #[test]
    fn a_default_this_scanner_cannot_read_is_marked_unread() {
        let p = parse(
            "on:\n  workflow_dispatch:\n    inputs:\n      notes:\n        required: true\n        description: >-\n          long\n          default: staging\n          required: false\n        default: |\n          line one\n          type: boolean\n      open:\n        default: \"a long\n          value\"\n      quoted:\n        default: \"a\\tb\"\n      plain:\n        default: 'it''s'\n      ok:\n        default: \"fine\"\n      quoted_desc:\n        required: true\n        description: \"Pick the env;\n          default: staging\"\n      below:\n        default:\n          \"prod\"\n      plain_on:\n        default: deploy to\n          staging only\n",
        );
        let inputs = p.dispatch.unwrap();
        let by = |n: &str| inputs.iter().find(|i| i.name == n).unwrap();
        assert!(by("notes").default_declared && by("notes").default.is_empty());
        assert!(by("notes").description.is_empty());
        // A block's text is never read as the input's keys.
        assert!(by("notes").required, "{:?}", by("notes"));
        assert_eq!(by("notes").kind, "");
        assert!(by("open").default_declared && by("open").default.is_empty(), "{:?}", by("open"));
        assert!(by("quoted").default_declared && by("quoted").default.is_empty());
        assert!(by("plain").default_declared && by("plain").default.is_empty());
        assert!(by("ok").default_declared);
        assert_eq!(by("ok").default, "fine");
        // A quoted description going on is text: it declares no default.
        assert!(!by("quoted_desc").default_declared, "{:?}", by("quoted_desc"));
        assert!(by("quoted_desc").required);
        // A default on the line below its key is declared, and not shown.
        assert!(by("below").default_declared && by("below").default.is_empty());
        // A plain default that goes on is not shown cut short.
        assert!(by("plain_on").default_declared && by("plain_on").default.is_empty());
    }

    #[test]
    fn a_realistic_workflow_yields_its_name_events_inputs_and_labels() {
        let p = parse(CI);
        assert_eq!(p.name.as_deref(), Some("CI"));
        assert!(p.events.contains(&"push".to_owned()), "{:?}", p.events);
        assert!(p.dispatchable() == Some(true));
        assert_eq!(p.jobs, vec!["build", "package"]);
        // The reason this module exists: `runs-on` is a label, and these are the labels a runner
        // must carry for this file to run at all.
        assert_eq!(p.runs_on, vec!["docker", "self-hosted", "arm64"]);

        let inputs = p.dispatch.unwrap();
        assert_eq!(inputs.len(), 2, "{inputs:?}");
        assert_eq!(inputs[0].name, "environment");
        assert_eq!(inputs[0].kind, "choice");
        assert!(inputs[0].required);
        assert_eq!(inputs[0].options, vec!["staging", "production"]);
        assert_eq!(inputs[0].description, "Where to deploy");
        assert_eq!(inputs[1].name, "verbose");
        assert_eq!(inputs[1].kind, "boolean");
        assert_eq!(inputs[1].default, "false");
        assert!(!inputs[1].required);
    }

    /// Bug this prevents: reporting `on: [push, workflow_dispatch]` as not dispatchable, so
    /// `fjo workflow list` says a workflow cannot be started when it can.
    /// Bug this prevents: a workflow refused for a trigger or an input it does declare, written in
    /// YAML this scanner does not read.
    #[test]
    fn what_on_is_not_understood_in_is_said_not_to_be() {
        let inputs = |under: &str| format!("on:\n  workflow_dispatch:\n    inputs:\n{under}");
        for odd in [
            "on: {workflow_dispatch: {}}\n".to_owned(),
            "on: *events\n".to_owned(),
            "on: [push,\n  workflow_dispatch]\n".to_owned(),
            "{on: workflow_dispatch}\n".to_owned(),
            "on:\n  <<: *triggers\n  push:\n".to_owned(),
            "on:\n  workflow_dispatch: {inputs: {env: {}}}\n".to_owned(),
            "on:\n  workflow_dispatch: &d\n    inputs:\n      env:\n".to_owned(),
            "on:\n  - {workflow_dispatch: {}}\n".to_owned(),
            "on:\n  - workflow_dispatch:\n      inputs:\n".to_owned(),
            "on: push\n---\non: workflow_dispatch\n".to_owned(),
            "jobs: {}\n".to_owned(),
            inputs("      <<: *common\n      env:\n"),
            inputs("      env: {type: choice}\n"),
            inputs("      env:\n        <<: *env\n"),
            inputs("      env:\n        options: *envs\n"),
            inputs("      env:\n        options:\n          - *prod\n"),
            inputs("      env:\n        options:\n          - - prod\n"),
            inputs("      env:\n        options: [\"a,b\", c]\n"),
            inputs("      env:\n        options: [a,\n          b]\n"),
            inputs("      env:\n        required: yes\n"),
            inputs("      my env:\n        required: true\n"),
            inputs("\tenv:\n"),
        ] {
            assert!(!parse(&odd).on_understood, "{odd}");
        }
        for plain in [
            "---\non: push\n".to_owned(),
            "on: [push, 'workflow_dispatch']\n".to_owned(),
            "\"on\":\n  push:\n    branches: &b [main]\n  workflow_dispatch: {}\n".to_owned(),
            "on:\n  schedule:\n    - cron: '0 0 * * *'\n  workflow_dispatch:\n".to_owned(),
            "x: &a {b: c}\non: push\njobs: {a: *a}\n".to_owned(),
            inputs(
                "      env: # where\n        description: |\n          a: {b}\n          &c\n        \
                 default: *x\n        type: choice\n        options:\n        - a b\n        - c:d\n",
            ),
        ] {
            assert!(parse(&plain).on_understood, "{plain}");
        }
    }

    /// Files with what Forgejo's own reader makes of the inputs of each (its Go types, read with the
    /// YAML library it uses): `=== name | whether fjo understands it | inputs`.
    const CASES: &str = include_str!("testdata/dispatch_inputs.txt");

    /// Bug this prevents: a dispatch refused for what the file does not say. What is understood is
    /// what Forgejo reads, and a file is not left to the server that could be checked here.
    #[test]
    fn what_is_understood_is_what_forgejo_reads() {
        let mut cases: Vec<(String, String)> = CASES
            .split("=== ")
            .skip(1)
            .map(|case| case.split_once('\n').map(|(a, b)| (a.into(), b.into())).unwrap())
            .collect();
        // The line endings of Windows, and the mark some editors put first.
        let (head, file) = cases[0].clone();
        cases.push((format!("crlf-{head}"), file.replace('\n', "\r\n")));
        assert!(cases.len() > 90, "{}", cases.len());
        let mut wrong = Vec::new();
        for (head, file) in &cases {
            let mut head = head.splitn(3, " | ");
            let mut next = || head.next().unwrap_or_else(|| panic!("{file}"));
            let (name, understood, truth) = (next(), next() == "yes", next());
            let parsed = parse(&format!("{file}jobs:\n  a:\n    runs-on: docker\n"));
            if parsed.on_understood != understood {
                wrong.push(format!("{name}: understood {}", parsed.on_understood));
            }
            if !parsed.on_understood {
                continue;
            }
            assert_eq!(parsed.runs_on, ["docker"], "{name}");
            let read = parsed.dispatch.map(|mut inputs| {
                inputs.sort_by(|a, b| a.name.cmp(&b.name));
                inputs
            });
            let shown = |default: &dyn Fn(&Input) -> bool| match &read {
                None => "none".to_owned(),
                Some(inputs) => {
                    let each = inputs.iter().map(|i| {
                        let some = i.choices().iter().filter(|o| !o.is_empty());
                        let options: Vec<String> = some.map(|o| format!("{o:?}")).collect();
                        format!(
                            "{}:{}:req={}:def={}:[{}]",
                            i.name,
                            i.kind,
                            i.required,
                            default(i),
                            options.join(", ")
                        )
                    });
                    each.collect::<Vec<_>>().join(" ; ")
                }
            };
            // Forgejo counts an empty default as none, where fjo leaves the input to the server.
            let read = shown(&|i| i.default_declared);
            let empty = shown(&|_| false);
            if read != truth && !(empty == truth && name.starts_with("default_")) {
                wrong.push(format!("{name}: {read}, not {truth}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// Bug this prevents: `on:` with its list at its own indentation read as no triggers at all.
    #[test]
    fn a_list_at_the_indentation_of_its_key_is_read() {
        let parsed = parse(
            "on:\n- push\n- workflow_dispatch\njobs:\n  a:\n    runs-on:\n    - docker\n    steps:\n    \
             - run: x\n",
        );
        assert_eq!(parsed.events, ["push", "workflow_dispatch"]);
        assert_eq!(parsed.dispatchable(), Some(true));
        assert_eq!((parsed.runs_on, parsed.jobs), (vec!["docker".into()], vec!["a".into()]));
        let parsed = parse(
            "on:\n  workflow_dispatch:\n    inputs:\n      env:\n        options:\n        - a\n        \
             - b\n        required: true\n",
        );
        let env = &parsed.dispatch.unwrap()[0];
        assert_eq!((env.options.as_slice(), env.required), (&["a".into(), "b".into()][..], true));
    }

    #[test]
    fn an_inline_event_list_is_recognised() {
        let p = parse("name: x\non: [push, workflow_dispatch]\njobs:\n  a:\n    runs-on: docker\n");
        assert!(p.dispatchable() == Some(true));
        assert_eq!(p.events, vec!["push", "workflow_dispatch"]);
        assert_eq!(p.dispatch.unwrap().len(), 0, "no inputs were declared");
    }

    /// Bug this prevents: missing `"on":`. YAML 1.1 reads bare `on` as the boolean true, so
    /// careful authors quote it — and a scanner that only matched `on:` would report those files
    /// as having no triggers at all.
    #[test]
    fn a_quoted_on_key_is_still_the_on_key() {
        let p = parse("\"on\":\n  workflow_dispatch:\n");
        assert!(p.dispatchable() == Some(true));
    }

    /// A `#` inside a quoted value is not a comment, and a comment is never a key.
    #[test]
    fn comments_are_stripped_but_urls_survive() {
        assert_eq!(strip_comment("name: CI # the name"), "name: CI");
        assert_eq!(strip_comment("url: 'http://x/#frag'"), "url: 'http://x/#frag'");
        assert_eq!(strip_comment("# whole line"), "");
        let p = parse("# name: NOPE\nname: real\n");
        assert_eq!(p.name.as_deref(), Some("real"));
    }

    /// A file with no `name:` falls back to the file name, which is what Forgejo's own UI shows.
    #[test]
    fn a_nameless_workflow_falls_back_to_its_file_name() {
        let p = parse("on: push\njobs:\n  a:\n    runs-on: docker\n");
        assert_eq!(p.display_name(".forgejo/workflows/release.yml"), "release.yml");
        assert!(p.dispatchable() != Some(true));
    }

    /// Four-space indentation is as legal as two, and job ids must be found either way.
    #[test]
    fn four_space_indentation_still_finds_the_jobs() {
        let p = parse("on: push\njobs:\n    build:\n        runs-on: docker\n");
        assert_eq!(p.jobs, vec!["build"]);
    }

    #[test]
    fn an_empty_or_garbage_file_does_not_panic() {
        assert_eq!(parse(""), Parsed::default());
        assert_eq!(parse("::::\n\t\n   \n").name, None);
        assert!(parse("not: yaml: really").dispatchable() != Some(true));
    }
}
