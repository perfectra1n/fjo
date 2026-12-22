#!/usr/bin/env python3
"""Source-scanning primitives for the fjo ratchets (`mise run panic-check` etc.).

This is the fjo analogue of kopiur's `crates/xtask/src/scan.rs`, and it makes the
same trade deliberately: it reads the workspace's `.rs` files as *text* and never
parses Rust. A parser is a dependency, a build-time cost, and a new way for a gate
to fail on valid source. Text scanning can only ever be conservative, which is the
property a ratchet needs -- an over-removal makes the count too low, never too
high, so the gate can nag but cannot cry wolf.

Three scrubbing passes, matching scan.rs:

  scrub()          -- strip comments and string/char literals, so a name that
                      appears only in a doc comment or an error message is not
                      mistaken for code. (`checks.rs` mentions `std::process::exit`
                      twice in prose for every one time it calls it.)
  strip_cfg_test() -- strip `#[cfg(test)]` items by brace matching, so test
                      fixtures do not count as shipping code.
  sources()        -- the `.rs` walker, excluding `generated/` and `tests/`.

Run any check with `--list` to print the offending file:line rows instead of just
the count, or `--summary` for a count per pattern; that is how you drain one.

Deliberately depends on nothing but a stock python3 (already assumed by this
repo's CI). Keep it that way: a lint gate that needs its own install step is a
lint gate people delete.
"""

import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
CRATES = os.path.join(ROOT, "crates")

# Crates that are test infrastructure rather than shipping code. `fjo-itest` is
# `publish = false` and its `src/lib.rs` is, by its own doc comment, "Harness for
# tests that run against a real Forgejo": it boots a container, bootstraps a
# token and tears it down. An unwrap there fails a test loudly, which is the
# behaviour you want — the same reason `tests/` directories are excluded.
# `fjo-testenv` is how the tests start git and fjo. They are
# named here rather than silently skipped so the carve-out is reviewable; only
# the panic check honours it (see `check_panic`), because the other two checks
# ask questions that are still meaningful about a harness.
TEST_CRATES = ("fjo-itest", "fjo-testenv")


# --- scrubbing -------------------------------------------------------------


def scrub(src: str, keep_quotes: bool = False) -> str:
    """Replace comments and string/char literals with spaces, preserving newlines.

    Handles line comments (`//`, `///`, `//!`), nesting-aware block comments, raw
    strings (`r"..."`, `r#"..."#`, ...), normal strings with escapes, and byte
    strings. Line numbers over the result still name the right source line.

    `keep_quotes` blanks a string literal's *interior* but leaves its delimiters
    standing, so `"main"` becomes `"    "` while `""` stays `""`. The zero-value
    check needs that one bit -- it has to tell `unwrap_or("")` from
    `unwrap_or("main")` -- and this is the cheapest way to expose it without
    exposing the contents: prose inside a literal still cannot match anything,
    and a literal that is merely full of spaces is not empty and does not match
    either. Offsets and line numbers are unchanged, so the flag is invisible to
    every caller that does not ask for it.
    """
    out = []
    i, n = 0, len(src)

    def blank(span: str) -> None:
        out.append("".join(c if c == "\n" else " " for c in span))

    def blank_str(span: str) -> None:
        # Keep the outer delimiters, blank everything between them.
        if keep_quotes and len(span) >= 2:
            out.append(span[0])
            blank(span[1:-1])
            out.append(span[-1])
        else:
            blank(span)

    while i < n:
        c = src[i]
        if c == "/" and src.startswith("//", i):
            j = src.find("\n", i)
            j = n if j < 0 else j
            blank(src[i:j])
            i = j
            continue
        if c == "/" and src.startswith("/*", i):
            start, depth, i = i, 1, i + 2
            while i < n and depth:
                if src.startswith("/*", i):
                    depth += 1
                    i += 2
                elif src.startswith("*/", i):
                    depth -= 1
                    i += 2
                else:
                    i += 1
            blank(src[start:i])
            continue
        # Raw string: r"..." / br#"..."# / ...
        m = re.match(r'[bc]?r(#*)"', src[i:])
        if m and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")):
            hashes = m.group(1)
            close = '"' + hashes
            j = src.find(close, i + m.end())
            j = n if j < 0 else j + len(close)
            # Only the quotes are kept, so `r#"x"#` reads as `"x"` does.
            quote = i + m.end() - 1
            blank(src[i:quote])
            blank_str(src[quote : j - len(hashes)])
            blank(src[j - len(hashes) : j])
            i = j
            continue
        if c == '"':
            start, i = i, i + 1
            while i < n:
                if src[i] == "\\":
                    i += 2
                    continue
                if src[i] == '"':
                    i += 1
                    break
                i += 1
            blank_str(src[start:i])
            continue
        # Char literal, but not a lifetime (`'a`) and not a label (`'outer:`).
        if c == "'" and re.match(r"'(?:\\.|[^\\'])'", src[i:]):
            j = i + len(re.match(r"'(?:\\.|[^\\'])'", src[i:]).group(0))
            blank(src[i:j])
            i = j
            continue
        out.append(c)
        i += 1
    return "".join(out)


def strip_cfg_test(src: str) -> str:
    """Blank out `#[cfg(test)]`-annotated items by brace matching.

    Line numbers survive, so a caller can still report file:line against the
    original. `mod tests { ... }` without the attribute is left alone on purpose:
    the attribute is the thing that means "not shipped".
    """
    out = list(src)
    for m in re.finditer(r"#\[cfg\(test\)\]", src):
        i = src.find("{", m.end())
        if i < 0:
            continue
        # Nothing but an item header may sit between the attribute and the brace.
        if "}" in src[m.end():i] or ";" in src[m.end():i]:
            continue
        depth, j = 0, i
        while j < len(src):
            if src[j] == "{":
                depth += 1
            elif src[j] == "}":
                depth -= 1
                if depth == 0:
                    j += 1
                    break
            j += 1
        for k in range(m.start(), min(j, len(src))):
            if out[k] != "\n":
                out[k] = " "
    return "".join(out)


def _cfg_test_modules():
    """Files that are a `#[cfg(test)] mod name;` submodule of another file.

    `strip_cfg_test` only sees attributes in the file it is given, so a test
    module living in its OWN file -- `#[cfg(test)] mod tests;` next to
    `tests.rs` -- would otherwise count as shipping code. (It is not
    hypothetical: `forgejo-core/src/context/git/tests.rs` is 54 unwraps of
    perfectly good test fixture.) Resolve the declaration to the path Rust
    would, and drop the whole subtree.
    """
    decl = re.compile(r"#\[cfg\(test\)\]\s*(?:pub\s+)?mod\s+(\w+)\s*;")
    out = set()
    for base, dirs, files in os.walk(CRATES):
        dirs[:] = [d for d in dirs if d != "generated"]
        for f in files:
            if not f.endswith(".rs"):
                continue
            path = os.path.join(base, f)
            with open(path, encoding="utf-8", errors="replace") as fh:
                src = scrub(fh.read())
            for name in decl.findall(src):
                owner = base if f in ("mod.rs", "lib.rs", "main.rs") else os.path.join(base, f[:-3])
                out.add(os.path.join(owner, name + ".rs"))
                out.add(os.path.join(owner, name))
    return out


def sources(skip_tests_dirs: bool = True, skip_test_crates: bool = False):
    """Every `.rs` file under crates/, minus generated output and test trees.

    `generated/` is excluded because it is machine-written: a ratchet over it
    would be a ratchet over the code generator's taste, and the drift guard
    (`cargo xtask codegen --check`) already owns that file tree. `tests/` is
    excluded because a test that unwraps is a test that fails loudly, which is
    the desired behaviour there.
    """
    cfg_test = _cfg_test_modules()
    excluded = tuple(os.path.join(CRATES, c) + os.sep for c in TEST_CRATES)
    for base, dirs, files in os.walk(CRATES):
        if skip_test_crates and (base + os.sep).startswith(excluded):
            dirs[:] = []
            continue
        dirs[:] = [
            d
            for d in sorted(dirs)
            if d != "generated"
            and not (skip_tests_dirs and d == "tests")
            and os.path.join(base, d) not in cfg_test
        ]
        for f in sorted(files):
            if not f.endswith(".rs"):
                continue
            path = os.path.join(base, f)
            if skip_tests_dirs and path in cfg_test:
                continue
            yield path


def rel(path: str) -> str:
    return os.path.relpath(path, ROOT)


def read(path: str, cfg_test: bool = True, keep_quotes: bool = False) -> str:
    with open(path, encoding="utf-8", errors="replace") as fh:
        src = fh.read()
    src = scrub(src, keep_quotes=keep_quotes)
    if cfg_test:
        src = strip_cfg_test(src)
    return src


# --- the checks ------------------------------------------------------------

PANIC_RE = re.compile(r"\bunwrap\(\)|\bexpect\(|\bpanic!|\btodo!|\bunimplemented!")


def check_panic():
    """Count panicking constructs in shipping (non-test, non-generated) code."""
    hits = []
    for path in sources(skip_test_crates=True):
        src = read(path)
        for lineno, line in enumerate(src.splitlines(), 1):
            for m in PANIC_RE.finditer(line):
                hits.append((rel(path), lineno, m.group(0)))
    return hits


def check_exit():
    """Count `std::process::exit` calls outside the one place that owns them."""
    owner = os.path.join(CRATES, "fjo", "src", "main.rs")
    hits = []
    for path in sources():
        if os.path.abspath(path) == owner:
            continue
        src = read(path)
        for lineno, line in enumerate(src.splitlines(), 1):
            if "std::process::exit" in line or re.search(r"\bprocess::exit\s*\(", line):
                hits.append((rel(path), lineno, "process::exit"))
    return hits


def check_support():
    """Count files outside cmd/admin/ that import the admin group's support module."""
    admin = os.path.join(CRATES, "fjo", "src", "cmd", "admin") + os.sep
    hits = []
    for path in sources(skip_tests_dirs=False):
        if os.path.abspath(path).startswith(admin):
            continue
        # cfg(test) imports count: a test-only reach into another group's private
        # module is still an edge in the module graph, and the target is zero.
        src = read(path, cfg_test=False)
        for lineno, line in enumerate(src.splitlines(), 1):
            if "crate::cmd::admin::support" in line:
                hits.append((rel(path), lineno, "admin::support"))
                break  # one per file: the unit here is the module, not the import
    return hits



# --- the zero-value-in-a-request-body check --------------------------------
#
# The bug this counts is small to write and expensive to ship. A generated
# request-body model spells a not-required field `Option<T>` with
# `skip_serializing_if = "Option::is_none"`, so a field the user never set is
# OMITTED from the JSON. That is not a style choice: it is the fix for a
# data-loss defect (commit b62c3d1), where every PATCH was a full overwrite that
# blanked whatever the user had not mentioned. A call site that writes
# `Some(x.unwrap_or_default())` hands the model the exact zero value the
# `Option` existed to omit, and the overwrite comes straight back.
#
# The live symptom was `fjo repo fork` answering `500 name is empty`, because
# the call site turned "no --fork-name" into `Some("")`. No test caught it and
# no test could have: `FakeTransport` accepts any body, so only an assertion on
# the SHAPE of the request -- `sent.get("name").is_none()` -- would fail, and
# almost none exist. This is a class the suite is structurally blind to, which
# is what a ratchet is for.
#
# WHY THIS IS TYPE-SCOPED AND NOT A GREP. A bare search for
# `Some(...unwrap_or_default())` is worse than no gate: this tree has
# `GlobalOpts { json: Some(String::new()) }`, `PageInfo { total_count: ... }`,
# `ResolveOptions`, and query clamps like
# `Some(i32::try_from(limit).unwrap_or(i32::MAX))`, none of which is the bug.
# So the set of fields that can be wrong is DERIVED from the generated models
# (`request_body_fields`): a field only counts if it really carries
# `skip_serializing_if = "Option::is_none"`. Query structs are not body models
# and drop out entirely; when the spec changes, the set follows codegen instead
# of rotting in a literal here.


def _category(inner: str) -> str:
    """Bucket an omittable field's inner type. The bucket decides one thing only:
    whether an UNCONDITIONAL zero literal is a defect or ordinary API usage."""
    t = inner.strip()
    if t == "String":
        return "string"
    if t in ("bool", "i8", "i16", "i32", "i64", "u8", "u16", "u32", "u64", "f32", "f64"):
        return "scalar"
    if t.startswith(("Vec<", "BTreeMap<", "HashMap<", "BTreeSet<", "HashSet<")):
        return "collection"
    return "other"


_MODEL_STRUCT = re.compile(r"pub struct (\w+) \{(.*?)\n\}", re.S)
_MODEL_FIELD = re.compile(
    r'skip_serializing_if = "Option::is_none"\)\]\s*\n\s*pub (\w+): Option<(.+?)>,'
)


def request_body_fields():
    """`{TypeName: {field: category}}` for every field in the workspace whose
    `Option` exists to be OMITTED.

    Derived, not listed. The membership test is the serde attribute itself --
    `skip_serializing_if = "Option::is_none"` on an `Option<T>` -- because that
    attribute IS the contract being protected; a naming convention would be a
    guess, and a literal list here would rot the first time the spec moved.
    Two consequences worth stating:

    * 119 of the generated models qualify and the rest do not, which is exactly
      the Response/RequestBody split the emitter makes (b62c3d1). Query structs
      have no such attribute, so the whole `Some(...unwrap_or(i32::MAX))` clamp
      family drops out of the scan before any expression is looked at.
    * the HAND-WRITTEN patch bodies qualify too -- `IssuePatch`, `LabelPatch`,
      `MilestonePatch`, `ReleasePatch` in `cmd/issue/shared.rs` are sparse PATCH
      bodies with the identical contract, and they are where the overwrite bug
      would hurt most. Scoping to `forgejo-model/src/generated/` would have left
      them uncovered.
    """
    out = {}
    # Its own walk, not `sources()`: that one skips `generated/`, which is
    # correct for call sites and exactly wrong here -- the generated models are
    # most of what defines the contract.
    for base, dirs, files in os.walk(CRATES):
        dirs[:] = sorted(dirs)
        for f in sorted(files):
            if not f.endswith(".rs"):
                continue
            with open(os.path.join(base, f), encoding="utf-8", errors="replace") as fh:
                src = fh.read()
            if "skip_serializing_if" not in src:
                continue
            for m in _MODEL_STRUCT.finditer(src):
                fields = {n: _category(t) for n, t in _MODEL_FIELD.findall(m.group(2))}
                if fields:
                    out.setdefault(m.group(1), {}).update(fields)
    return out


# A value indistinguishable from "the user said nothing". `""` survives scrubbing
# only because `keep_quotes` leaves the delimiters standing; a literal with any
# content scrubs to `"   "`, which does not match.
_ZERO_LITERAL = re.compile(
    r"""^(?:
        String::new\(\) | String::default\(\) | String::from\(""\)
      | ""(?:\s*\.\s*(?:to_string|to_owned|into)\(\))?
      | Vec::new\(\) | Vec::default\(\) | vec!\[\s*\]
      | (?:BTreeMap|HashMap|BTreeSet|HashSet)::new\(\)
      | (?:[\w:]+::)?default\(\) | <[^<>]+>::default\(\)
      | 0(?:_?[iuf]\d+)? | 0\.0 | false
    )$""",
    re.X,
)
# Callables that PRODUCE one, for `unwrap_or_else`.
_ZERO_FN = re.compile(r"^(?:String|Vec|BTreeMap|HashMap|BTreeSet|HashSet|Default)::(?:new|default)$")


def _matching(s: str, i: int) -> int:
    """Index of the bracket closing the one at s[i], or -1."""
    pairs = {"(": ")", "[": "]", "{": "}"}
    close, depth = pairs[s[i]], 0
    for j in range(i, len(s)):
        if s[j] in pairs:
            depth += 1
        elif s[j] in ")]}":
            depth -= 1
            if depth == 0:
                return j if s[j] == close else -1
    return -1


def _split_top(s: str, sep: str = ","):
    """Split on `sep` at bracket depth 0. Angle brackets are NOT tracked: `<` is
    also a comparison operator, and guessing wrong there would invent syntax. A
    generic with a comma in it therefore splits one expression into fragments
    that simply fail to match -- an undercount, which is the direction a ratchet
    is allowed to be wrong in."""
    out, cur, depth = [], "", 0
    for ch in s:
        if ch in "([{":
            depth += 1
        elif ch in ")]}":
            depth -= 1
        if ch == sep and depth == 0:
            out.append(cur)
            cur = ""
        else:
            cur += ch
    out.append(cur)
    return out


def _tail_call(e: str):
    """`(method, arg_text)` if `e` is a method call in RESULT position -- i.e. the
    whole expression is `<receiver>.method(...)`. Anything nested deeper is not
    what the field receives, so `Some(xs.map(|x| x.unwrap_or_default()).collect())`
    is not a hit."""
    if not e.endswith(")"):
        return None
    open_paren = -1
    depth = 0
    for j in range(len(e) - 1, -1, -1):
        if e[j] == ")":
            depth += 1
        elif e[j] == "(":
            depth -= 1
            if depth == 0:
                open_paren = j
                break
    if open_paren < 0:
        return None
    head = e[:open_paren]
    m = re.search(r"\.\s*(\w+)\s*$", head)
    if not m:
        return None
    # The dot must itself sit at depth 0 of the whole expression.
    depth = 0
    for c in head[: m.start()]:
        if c in "([{":
            depth += 1
        elif c in ")]}":
            depth -= 1
    if depth != 0:
        return None
    return m.group(1), e[open_paren + 1 : -1]


def _blocks(e: str):
    """Every brace group at depth 0 -- the arms of an `if` chain or a `match`."""
    out, i = [], 0
    while i < len(e):
        if e[i] == "{":
            j = _matching(e, i)
            if j < 0:
                break
            out.append(e[i + 1 : j])
            i = j + 1
        elif e[i] in "([":
            j = _matching(e, i)
            i = len(e) if j < 0 else j + 1
        else:
            i += 1
    return out


def _tail_expr(block: str) -> str:
    """The value a block evaluates to: the text after its last top-level `;`."""
    return _split_top(block, ";")[-1].strip()


def zero_kind(e: str, _depth: int = 0):
    """`"fallback"`, `"literal"`, or None for an expression in value position.

    `fallback`  -- an absence is being collapsed into a zero. This IS the bug,
                   whatever the field's type: `unwrap_or_default()`,
                   `unwrap_or("")`, `unwrap_or_else(String::new)`, or an
                   `if`/`match` with a zero arm.
    `literal`   -- an unconditional zero constant. The bug only for a string or
                   a nested model; for a collection or a number an explicit
                   empty is ordinary API usage (see the caller).
    """
    if _depth > 8:
        return None
    e = " ".join(e.split())
    while e.startswith("(") and _matching(e, 0) == len(e) - 1:
        e = e[1:-1].strip()
    if not e:
        return None
    if e.startswith("{") and _matching(e, 0) == len(e) - 1:
        return zero_kind(_tail_expr(e[1:-1]), _depth + 1)
    if re.match(r"^if\b", e) or re.match(r"^match\b", e):
        arms = []
        for b in _blocks(e):
            if re.match(r"^if\b", e):
                arms.append(_tail_expr(b))
            else:
                for part in _split_top(b):
                    if "=>" in part:
                        arms.append(part.split("=>", 1)[1].strip())
        # A conditional that can yield a zero is collapsing a case into "unset".
        return "fallback" if any(zero_kind(a, _depth + 1) for a in arms) else None
    call = _tail_call(e)
    if call:
        name, arg = call
        arg = " ".join(arg.split())
        if name == "unwrap_or_default":
            return "fallback"
        if name == "unwrap_or" and _ZERO_LITERAL.match(arg):
            return "fallback"
        if name == "unwrap_or_else":
            body = re.sub(r"^\|[^|]*\|\s*", "", arg).strip()
            if _ZERO_FN.match(arg) or zero_kind(body, _depth + 1):
                return "fallback"
        # Any OTHER trailing method falls through to the literal test rather
        # than returning: `"".to_owned()` is a method call and is still a zero.
    return "literal" if _ZERO_LITERAL.match(e) else None


def option_fallback(e):
    """Is this an `Option` expression that turns `None` into a zero?

    `x.or(Some(String::new()))` and `x.or_else(|| Some(0))` are the same bug as
    `Some(x.unwrap_or_default())` -- an absence collapsed into a zero the model
    would otherwise omit -- but they are not spelled `Some(...)` at the top
    level, so the caller's `Some(` match skips them. They reach the field as an
    `Option`, which is exactly why they look innocent.

    Only a zero counts: `x.or(Some(default_branch))` is a real fallback value
    and none of this check's business.
    """
    call = _tail_call(e)
    if not call:
        return False
    name, arg = call
    arg = " ".join(arg.split())
    if name not in ("or", "or_else"):
        return False
    if name == "or_else":
        arg = re.sub(r"^\|[^|]*\|\s*", "", arg).strip()
    m = re.match(r"^Some\s*\((.*)\)$", arg, re.S)
    if not m or _matching(arg, arg.index("(")) != len(arg) - 1:
        return False
    return zero_kind(m.group(1).strip()) is not None


# A `Type {` that is a declaration or a destructuring pattern, not a literal.
_NOT_A_LITERAL = re.compile(r"(?:\b(?:struct|enum|union|trait|impl|let)\b|=>)\s*$")


def _let_bindings(src: str):
    """`[(offset, name, rhs)]` for every `let` in the file, so a body field
    initialised from a local (`AddTimeOption { .., user_name }`) can still be
    read. That spelling is not hypothetical: it is how `times/mod.rs` holds the
    value that used to be `Some(String::new())`."""
    out = []
    for m in re.finditer(r"\blet\s+(?:mut\s+)?(\w+)\s*(?::[^=;]*)?=\s*", src):
        rest = src[m.end() :]
        end = len(_split_top(rest, ";")[0])
        out.append((m.start(), m.group(1), rest[:end]))
    return out


def read_text(src: str) -> str:
    """The scrubbing pipeline applied to a string rather than a file, so the
    self-test's fixtures go through exactly what real source goes through."""
    return strip_cfg_test(scrub(src, keep_quotes=True))


def _body_locals(src: str, omit):
    """`[(offset, name, Type)]` for locals visibly bound to a request-body type.

    A sparse PATCH body is usually built by assignment rather than in one
    literal -- `let mut patch = IssuePatch::default(); ... patch.title =
    Some(t);` -- so the literal scan alone would not see it. The receiver's type
    has to be RESOLVED rather than guessed: matching on the field name alone
    would flag `out.name`, `ctx.path` and `self.branch`, none of which is a
    request body, and a gate with false positives is one somebody deletes.
    """
    names = "|".join(sorted(omit, key=len, reverse=True))
    pat = re.compile(
        r"\blet\s+(?:mut\s+)?(\w+)\s*(?::\s*(%s)\s*)?=\s*(%s)\s*(?:\{|::\s*default\s*\()"
        % (names, names)
    )
    return [(m.start(), m.group(1), m.group(3) or m.group(2)) for m in pat.finditer(src)]


def _nearest(bindings, name, before):
    prior = [b for b in bindings if b[1] == name and b[0] < before]
    return max(prior) if prior else None


def scan_text(src: str, omit):
    """`[(lineno, "Type.field")]` for one already-scrubbed file body."""
    names = "|".join(sorted(omit, key=len, reverse=True))
    if not names:
        return []
    literal = re.compile(r"\b(%s)\s*\{" % names)
    hits, lets = [], None
    for m in literal.finditer(src):
        ty = m.group(1)
        if _NOT_A_LITERAL.search(src[: m.start()].rstrip()):
            continue
        close = _matching(src, m.end() - 1)
        if close < 0:
            continue
        lineno = src.count("\n", 0, m.start()) + 1
        for part in _split_top(src[m.end() : close]):
            part = " ".join(part.split())
            if not part or part.startswith(".."):
                continue
            fm = re.match(r"^(\w+)\s*:\s*(.*)$", part)
            field, expr = (fm.group(1), fm.group(2)) if fm else (part, part)
            cat = omit[ty].get(field)
            if cat is None:
                continue
            if re.fullmatch(r"[A-Za-z_]\w*", expr):
                # Initialised from a local, as in
                # `AddTimeOption { created: None, time, user_name }`. Not
                # hypothetical: that is exactly how times/mod.rs now holds the
                # value that used to be built with `String::new()`, so a scan
                # that only reads inline expressions would miss a regression
                # there. Nearest preceding binding of the name wins.
                if lets is None:
                    lets = _let_bindings(src)
                prior = [b for b in lets if b[1] == expr and b[0] < m.start()]
                if not prior:
                    continue
                expr = max(prior)[2]
            expr = " ".join(expr.split())
            inner = re.match(r"^Some\s*\((.*)\)$", expr, re.S)
            # The paren opened by `Some(` must close at the very end, so
            # `Some(a) + f(b)` is not read as `Some(a) + f(b)` inside a `Some`.
            if not inner or _matching(expr, expr.index("(")) != len(expr) - 1:
                # Not a `Some(...)`, but an Option-typed expression can still
                # manufacture one from nothing.
                if option_fallback(expr):
                    hits.append((lineno, "%s.%s" % (ty, field)))
                continue
            kind = zero_kind(inner.group(1))
            if kind == "fallback" or (kind == "literal" and cat in ("string", "other")):
                hits.append((lineno, "%s.%s" % (ty, field)))

    # `patch.title = Some(...)` on a local whose type resolves to a body model.
    locals_ = _body_locals(src, omit)
    if locals_:
        for m in re.finditer(r"\b(\w+)\s*\.\s*(\w+)\s*=\s*Some\s*\(", src):
            bind = _nearest(locals_, m.group(1), m.start())
            if not bind:
                continue
            cat = omit.get(bind[2], {}).get(m.group(2))
            if cat is None:
                continue
            rhs = _split_top(src[m.end() - len("Some("):], ";")[0].strip()
            inner = re.match(r"^Some\s*\((.*)\)$", " ".join(rhs.split()), re.S)
            if not inner:
                continue
            kind = zero_kind(inner.group(1))
            if kind == "fallback" or (kind == "literal" and cat in ("string", "other")):
                hits.append(
                    (src.count("\n", 0, m.start()) + 1, "%s.%s" % (bind[2], m.group(2)))
                )
    return hits


def check_zero_body():
    """Count zero values written into request-body fields whose `Option` exists
    to omit them."""
    omit = request_body_fields()
    if not omit:
        return []
    hits = []
    for path in sources():
        # keep_quotes so `unwrap_or("")` is distinguishable from
        # `unwrap_or("main")`. Comments are still blanked, so a `///` example or
        # a quoted server message can never be counted as code.
        for lineno, what in scan_text(read(path, keep_quotes=True), omit):
            hits.append((rel(path), lineno, what))
    return hits


# --- the shared-plumbing check ---------------------------------------------
#
# The porcelain has ONE place for each cross-cutting job: prompting and the
# browser (`cmd/support/interact.rs`), output (`output/`), argument grammar
# (`args/`), the usage error, environment variables (`env.rs`). A command that
# reaches past them still compiles and usually still works, which is exactly why
# it needs a gate: the second implementation drifts from the first (a prompt
# that ignores `--no-input`, a browser call that blocks in a pipe, a state
# compared as a string after clap already typed it) and nothing fails until a
# user hits the difference.
#
# Each pattern is a regex over SCRUBBED text, so a doc comment or an error
# message that names the construct never counts. Two patterns need one more bit
# than scrubbing leaves, and read it from the original source at the same
# offset (scrubbing preserves offsets): the `"FJO_` prefix of an env-var name,
# and the receiver of a `.as_str()` comparison, which may be spelled
# `item["state"]`.
#
# A file's `use` declarations are read too, so an owner's construct is counted
# under the name it was imported as: `use inquire as ask`, `use std::env` then
# `env::var(..)`, `use ErrorKind::*` then `Usage(..)`.
#
# What it still cannot see, because it reads text and not types:
#   - a name that reaches the file any other way: through a `pub use` in
#     another module, a glob over a module that re-exports it, a type alias, a
#     macro, or a `let` binding holding the function;
#   - a variable's name that is not a literal at the call: `var(KEY)`,
#     `var(format!(..))`, or a scan of `std::env::vars()`;
#   - a state compared after leaving its receiver: `let s = pr.state.as_str();`
#     then `s == "open"`, or a method that names no state (`pr.phase()`), and a
#     `String` field compared directly (`pr.state == "open"`);
#   - a stderr handle passed in as a `Write`.
# Those are for review; clippy's `disallowed_methods` covers the streams by type.

# Each owner (a path prefix: a directory or one file) is exempt from the labels
# it owns and from nothing else, so an owner that reaches past *another*
# owner's plumbing still counts.
_PLUMBING_OWNERS = {
    # The one place a prompt is shown or a browser opened.
    "crates/fjo/src/cmd/support/interact.rs": {"inquire", "open::that/with"},
    # The output pipeline is defined in `output`, and built for a command by
    # `support::machine`.
    "crates/fjo/src/output/": {"Pipeline::new", "io::stderr"},
    "crates/fjo/src/cmd/support/machine.rs": {"Pipeline::new"},
    # Typed arguments, with their possible values, live in `args`.
    "crates/fjo/src/args/": {"value_parser = ["},
}


def _owned_labels(path: str) -> set:
    """The labels the owner(s) of `path` own."""
    owned = set()
    for prefix, labels in _PLUMBING_OWNERS.items():
        if path.startswith(prefix):
            owned |= labels
    return owned

# (label, regex over scrubbed text without its `use` declarations, path
# prefixes that own the construct)
_PLUMBING_SIMPLE = [
    ("inquire", re.compile(r"(?<![\w:])(?:::)?inquire::"), ()),
    ("open::that/with", re.compile(r"(?<![\w:])(?:::)?open::(?:that|with)\w*"), ()),
    ("Pipeline::new", re.compile(r"\bPipeline::new\s*\("), ()),
    # `forgejo_core::error::usage` is the one constructor, and `support` re-exports it.
    ("fn usage", re.compile(r"\bfn\s+usage\s*\("), ("crates/forgejo-core/src/error/",)),
    ("value_parser = [", re.compile(r"\bvalue_parser\s*=\s*\["), ()),
]

_STATE_WORD = re.compile(r"(?i)state|status|conclusion")
_AS_STR = re.compile(r"\.\s*as_(?:str|deref)\s*\(\s*\)")
_EQ_LITERAL = re.compile(r'\.\s*(?:eq|ne)\s*\(\s*&?\s*(?:Some\s*\(\s*)?"')
_DBG = re.compile(r"\bdbg!")
_PRINT = re.compile(r"\beprint(?:ln)?!")
_ALLOW = re.compile(r"#!?\[\s*(allow|expect)\s*\(")
_CFG_ATTR = re.compile(r"#!?\[\s*cfg_attr\s*\(")
_USE = re.compile(r"\buse\s+([^;]+);")
_EXTERN = re.compile(r"\bextern\s+crate\s+(\w+)(?:\s+as\s+(\w+))?\s*;")
# A path, with a word before a leading `::` only when that is part of it: `return ::a::b` is not
# `return::a::b`.
_PATH = re.compile(
    r"(?:\b(?!(?:as|box|break|const|dyn|else|for|if|impl|in|let|match|move|mut|ref|return|static"
    r"|where|while|yield)\b)\w+\s*)?::\s*\w+(?:\s*::\s*\w+)*"
)
# A string literal, or `Some(..)` of one, either side of a comparison.
_THEN_LITERAL = re.compile(r'(?:==|!=)\s*(?:Some\s*\(\s*)?"')
_LITERAL_THEN = re.compile(r'"\s*\)?\s*(?:==|!=)$')


def _joined(scrubbed: str) -> str:
    """`scrubbed` with no space inside a path: `env :: var` becomes `  env::var`.
    What follows the path keeps its offset."""

    def join(m):
        path = re.sub(r"\s+", "", m.group(0))
        return "".join(c for c in m.group(0) if c.isspace()) + path

    return _PATH.sub(join, scrubbed)


def _imports(scrubbed: str):
    """`[(offset, path, name)]`: each name a `use` or an `extern crate`
    declaration brings in, with the path it stands for. A glob's name is `*`."""
    out = []

    def expand(tree: str, prefix: str, at: int):
        tree = tree.strip()
        brace = tree.find("{")
        if brace >= 0:
            for part in _split_top(tree[brace + 1 : tree.rfind("}")]):
                expand(part, prefix + tree[:brace].strip(), at)
            return
        path, _, alias = tree.partition(" as ")
        path = re.sub(r"\s+", "", prefix + path)
        if path.endswith("::self"):
            path = path[: -len("::self")]
        if path:
            path = path.lstrip(":")
            out.append((at, path, alias.strip() or path.rsplit("::", 1)[-1]))

    for m in _USE.finditer(scrubbed):
        expand(m.group(1), "", m.start())
    for m in _EXTERN.finditer(scrubbed):
        out.append((m.start(), m.group(1), m.group(2) or m.group(1)))
    return out


def _spelled(full: str, imports) -> str:
    """A regex for `full` (a path such as `std::env::var`), written out or
    under any name `imports` gives it or a module it is in."""
    head, _, last = full.rpartition("::")
    names = {full}
    for _, path, name in imports:
        if path == full:
            names.add(name)
        elif name == "*" and path == head + "::*":
            names.add(last)
        elif full.startswith(path + "::"):
            names.add(name + full[len(path) :])
    # `crate::env::var` is another path that ends the same way.
    return r"(?<![\w:.])(?:::)?(?:%s)\b" % "|".join(sorted(map(re.escape, names)))


def _usage_variant(imports):
    """[`_spelled`] for `ErrorKind::Usage`, however much of its path is
    written, or imported."""
    names = {r"\bErrorKind::Usage"}
    for _, path, name in imports:
        path = "::" + path
        if path.endswith("::ErrorKind"):
            names.add(r"(?<![\w:])%s::Usage" % re.escape(name))
        elif path.endswith("::ErrorKind::Usage"):
            names.add(r"(?<![\w:])%s" % re.escape(name))
        elif path.endswith("::ErrorKind::*"):
            names.add(r"(?<![\w:])Usage")
    return re.compile(r"(?:%s)\b(?!\s*::)" % "|".join(sorted(names)))


def _receiver_start(s: str, end: int) -> int:
    """Walk back from `end` over a receiver chain -- identifiers, `.`, `::`,
    `&`/`*`, and balanced `(...)`/`[...]` -- and return where it starts."""
    i = end
    while i > 0:
        c = s[i - 1]
        if c.isalnum() or c in "_.:&*":
            i -= 1
        elif c in ")]":
            depth, j = 0, i - 1
            while j >= 0:
                if s[j] in ")]":
                    depth += 1
                elif s[j] in "([":
                    depth -= 1
                    if depth == 0:
                        break
                j -= 1
            if j < 0:
                break
            i = j
        elif c.isspace() and s[i:].lstrip().startswith("."):
            # A chain continued on the next line: `pr\n    .state`.
            i -= 1
        else:
            break
    return i


def _enclosing_open(s: str, i: int) -> int:
    """Index of the unmatched bracket that encloses position `i`, or -1."""
    depth = 0
    for j in range(i - 1, -1, -1):
        if s[j] in ")]}":
            depth += 1
        elif s[j] in "([{":
            if depth == 0:
                return j
            depth -= 1
    return -1


def _is_pattern(s: str, m, opening: int) -> bool:
    """Is the `Variant(` at `m`, whose `(` is at `opening`, a pattern -- a match
    arm, an or-pattern, a `let`, the second argument of `matches!`, alone or
    inside a tuple, a slice, a struct or another variant's pattern -- rather than
    a construction? Reading a usage error's message back is not building a second
    one."""
    start, close = m.start(), _matching(s, opening)
    while close >= 0:
        before = s[max(0, start - 400) : start]
        # Compared with: `k if k == Variant(m) =>`.
        if re.search(r"[=!]=\s*&?\s*$", before):
            return False
        # Anywhere in a `let`'s pattern, which ends at its `=`.
        if re.search(r"\blet\b[^=;{}]*$", before):
            return True
        after = s[close + 1 :]
        # `||` is a boolean or, not an or-pattern's lone `|`.
        if re.match(r"\s*(?:=>|\|(?!\|)|if\b)", after):
            return True
        # An element of something larger: that is the pattern, or the construction.
        if not re.match(r"\s*[,)\]}]", after):
            return False
        within = _enclosing_open(s, start)
        if within < 0:
            return False
        ahead = s[:within].rstrip()
        if re.search(r"\bmatches!$", ahead):
            args = _split_top(s[within + 1 : start])
            return len(args) > 1 and not re.search(r"\bif\b", args[-1])
        close = _matching(s, within)
        # A call's parens (`refuse(..)`), an index and a block hold something being built, never
        # a pattern's element. A tuple and a slice are climbed, and a variant's or a struct's
        # brackets (`Some(..)`, `Failed { .. }`), which the tests above then decide from where
        # the whole of it stands.
        variant = _VARIANT_CALLEE.search(ahead)
        if variant and s[within] in "({":
            start = variant.start()
        elif s[within] == "{" or _is_call_paren(s, within) or ahead[-1:] in ("]", ")"):
            return False
        else:
            start = within
    return False


# The path a variant or a struct is named by, ending at its bracket: `Some`, `ErrorKind::Usage`.
# A function's name is snake_case; a macro's ends with `!`, which this never matches.
_VARIANT_CALLEE = re.compile(r"(?<![\w:])(?:[A-Za-z_]\w*::)*[A-Z]\w*$")


_NOT_A_CALLEE = re.compile(r"\b(?:match|let|if|while|for|in|return|else|move)$")


def _is_call_paren(s: str, i: int) -> bool:
    """Is the bracket at `i` a call's, a macro's or an index's (`f(`, `Some(`,
    `vec![`, `a[`) rather than a tuple's or a slice's (`(a, b)`, `match (a, b)`)?"""
    before = s[:i].rstrip()
    if not before:
        return False
    if before[-1] == "!":
        return True
    return (before[-1].isalnum() or before[-1] == "_") and not _NOT_A_CALLEE.search(before)


def _relpath(path: str) -> str:
    return path.replace(os.sep, "/")


def scan_plumbing_text(scrubbed: str, original: str, path: str):
    """`[(lineno, label)]` for one file. `scrubbed` is `read(.., keep_quotes=True)`
    of `original`; `path` is repo-relative and decides which owners are exempt."""
    path = _relpath(path)
    owned = _owned_labels(path)
    hits = []

    def line_of(off: int) -> int:
        return scrubbed.count("\n", 0, off) + 1

    imports = _imports(scrubbed)
    # Paths without spaces in them, and each `use` declaration blank: what it
    # imports is judged by path below, once, however the braces are written.
    code = _joined(scrubbed)
    for declaration in (_USE, _EXTERN):
        code = declaration.sub(lambda m: re.sub(r"[^\n]", " ", m.group(0)), code)

    for label, pat, extra_owners in _PLUMBING_SIMPLE:
        if label in owned or (extra_owners and path.startswith(extra_owners)):
            continue
        for m in pat.finditer(code):
            hits.append((line_of(m.start()), label))
    for at, what, _ in imports:
        for crate, label in (("inquire", "inquire"), ("open", "open::that/with")):
            if what.split("::")[0] == crate and label not in owned:
                hits.append((line_of(at), label))

    # `ErrorKind::Usage(..)` built, or named as the function that builds one
    # (`map_err(ErrorKind::Usage)`).
    if not path.startswith("crates/forgejo-core/src/error/"):
        for m in _usage_variant(imports).finditer(code):
            call = re.match(r"\s*\(", code[m.end() :])
            if not (call and _is_pattern(code, m, m.end() + call.end() - 1)):
                hits.append((line_of(m.start()), "ErrorKind::Usage"))

    # `x.state.as_str() == "open"` and `match x.status.as_str() { .. }`: a
    # state compared as a string after it should already have been typed.
    for m in _AS_STR.finditer(scrubbed):
        start = _receiver_start(scrubbed, m.start())
        receiver = original[start : m.start()]
        if not _STATE_WORD.search(receiver):
            continue
        after = scrubbed[m.end() :].lstrip()
        before = scrubbed[:start].rstrip()
        if _THEN_LITERAL.match(after) or _LITERAL_THEN.search(before):
            hits.append((line_of(m.start()), "state.as_str() == \"..\""))
        elif re.search(r"\bmatch$|\bmatches!\s*\($", before):
            # An optional state may be asked for only to see whether there is one.
            opening = scrubbed.find("{", m.end()) if before.endswith("match") else len(before) - 1
            within = scrubbed[opening : _matching(scrubbed, opening)] if opening >= 0 else ""
            if "deref" in m.group(0) and not re.search(r'\bSome\s*\(\s*"', within):
                continue
            hits.append((line_of(m.start()), "match state.as_str()"))

    # `x.state.eq("open")`, whatever stands between the state and the `.eq`.
    for m in _EQ_LITERAL.finditer(scrubbed):
        if _STATE_WORD.search(original[_receiver_start(scrubbed, m.start()) : m.start()]):
            hits.append((line_of(m.start()), "state.as_str() == \"..\""))

    # `std::env::var("FJO_..")` outside the module that owns the variables.
    # `crate::env::var(..)` is that module, so the path must start at `std`.
    if path not in ("crates/fjo/src/env.rs", "crates/fjo/src/runtime.rs"):
        for name in ("std::env::var", "std::env::var_os"):
            for m in re.finditer(_spelled(name, imports) + r'\s*\(\s*"', code):
                if original.startswith("FJO_", m.end()):
                    hits.append((line_of(m.start()), 'std::env::var("FJO_'))

    # Direct stderr writes. main.rs and exit.rs own the process's last words;
    # xtask is a developer tool whose stderr IS its interface.
    if path not in ("crates/fjo/src/main.rs", "crates/fjo/src/exit.rs") and not path.startswith(
        "crates/xtask/"
    ):
        for m in _PRINT.finditer(scrubbed):
            hits.append((line_of(m.start()), "eprintln!/eprint!"))
        # The unguarded handle; `output::stderr()` is the one that escapes what a
        # terminal would act on, and `output` is where that is made from this.
        if "io::stderr" not in owned:
            # The function itself counts, called or not: `let h = std::io::stderr;`.
            for m in re.finditer(_spelled("std::io::stderr", imports) + r"(?!\s*::)", code):
                hits.append((line_of(m.start()), "io::stderr"))

    for m in _DBG.finditer(scrubbed):
        hits.append((line_of(m.start()), "dbg!"))

    # `#[allow(..)]` and `#[expect(..)]` must say why. Owners are not exempt:
    # this is not plumbing, it is the rule that every suppression carries its
    # reason.
    def args_of(m) -> str:
        close = _matching(scrubbed, m.end() - 1)
        return scrubbed[m.end() : close if close >= 0 else len(scrubbed)]

    found = [(m, m.group(1), args_of(m)) for m in _ALLOW.finditer(scrubbed)]
    for m in _CFG_ATTR.finditer(scrubbed):
        args = args_of(m)
        found += [(m, kind, args) for kind in re.findall(r"\b(allow|expect)\s*\(", args)]
    for m, kind, args in found:
        if not re.search(r"\breason\s*=", args):
            hits.append((line_of(m.start()), "#[%s] without reason" % kind))
    return hits


def check_plumbing():
    """Count bypasses of the shared porcelain plumbing outside the modules that
    own it."""
    hits = []
    for path in sources(skip_test_crates=True):
        with open(path, encoding="utf-8", errors="replace") as fh:
            original = fh.read()
        scrubbed = strip_cfg_test(scrub(original, keep_quotes=True))
        for lineno, what in scan_plumbing_text(scrubbed, original, rel(path)):
            hits.append((rel(path), lineno, what))
    return sorted(hits, key=lambda h: (h[2], h[0], h[1]))


CHECKS = {
    "panic": check_panic,
    "exit": check_exit,
    "support": check_support,
    "zero": check_zero_body,
    "plumbing": check_plumbing,
}


# --- self-test -------------------------------------------------------------
#
# `zero` is the check whose correctness is least obvious by reading it: `panic`,
# `exit` and `support` are a regex over scrubbed text, this one classifies Rust
# expressions. A scan that is wrong in EITHER direction makes the gate
# worthless -- a miss is a gate that never fires, and a false positive is a gate
# that the first person it inconveniences deletes. So the classifier is pinned
# by fixtures, and `zero-check` runs them before it counts anything. `plumbing`
# has fixtures of its own, further down.
#
# Every FLAG case below is a spelling that was actually found in this tree when
# the bug was fixed, and every SKIP case is something the tree actually contains
# today that must not count.

_ZERO_FIXTURES = [
    # (should_flag, field category, the expression inside `Some(...)`, why)
    (True, "string", "args.fork_name.clone().unwrap_or_default()", "repo fork: the 500"),
    (True, "string", "x.unwrap_or_else(String::new)", "unwrap_or_else spelling"),
    (True, "string", "x.unwrap_or_else(|| String::new())", "closure spelling"),
    (True, "string", 'x.unwrap_or("")', "empty-string fallback"),
    (True, "string", "String::new()", "admin/repo.rs: the bare literal"),
    (True, "string", '"".to_owned()', "same, other spelling"),
    (True, "string", "if seeded { s } else { String::new() }", "repo/create.rs"),
    (True, "string", "match x { None => String::new(), Some(v) => v }", "times/mod.rs"),
    (True, "collection", "a.rule.clone().unwrap_or_default()", "a fallback is the bug for any type"),
    (True, "scalar", "n.unwrap_or_default()", "likewise"),
    (True, "other", "Default::default()", "a nested model's own zero is still a zero"),
    (True, "string", "{ let t = s; t.unwrap_or_default() }", "block tail position"),
    (True, "other", "VisibilityMode::default()", "a named type's zero is still a zero"),
    # Must NOT flag: none of these substitutes a zero for "the user said nothing".
    (False, "string", "args.full_name.clone().unwrap_or_else(|| current.full_name.clone())", "org.rs read-modify-write"),
    (False, "string", "a.title.clone().unwrap_or_else(|| a.tag.clone())", "release.rs: name falls back to the tag"),
    (False, "string", 'args.message.clone().unwrap_or_else(|| format!("edit {}", t))', "wiki commit message"),
    (False, "scalar", "i32::try_from(limit).unwrap_or(i32::MAX)", "query clamp"),
    (False, "collection", "Vec::new()", "an explicit empty list is ordinary on a create"),
    (False, "scalar", "0", "admin/quota.rs: an explicit zero limit is documented and deliberate"),
    (False, "scalar", "false", "an explicit false is ordinary"),
    (False, "string", "current.description.clone()", "a real value"),
    (False, "collection", "xs.iter().map(|x| x.clone().unwrap_or_default()).collect()", "the zero is per element, not the field"),
    (False, "string", "if a { b } else { c }", "both arms are real values"),
    (False, "string", "s.unwrap_or_else(|| other.clone())", "a meaningful fallback"),
    (False, "string", "x.unwrap_or_default().len()", "the zero is not what the field receives"),
    (False, "string", "f(x.unwrap_or_default())", "same: not in result position"),
    (False, "string", 'x.as_deref().unwrap_or("main").to_owned()', "a real default branch name"),
    (False, "string", "x.default()", "a method called `default` on a value is not `T::default()`"),
]

# A file whose only mention of the pattern is PROSE. Three times in one session a
# text search matched a doc comment *about* a defect and reported it as the
# defect, so this is pinned rather than assumed. The `#[cfg(test)]` fixture at
# the bottom is the second half of the same point: a test may construct a
# deliberately-wrong body to assert the shape of the request.
_PROSE_FIXTURE = r"""
//! Do not write `CreateForkOption { name: Some(a.fork_name.unwrap_or_default()) }`:
//! that turns "unset" into `Some("")` and the server answers `500 name is empty`.
/// ```
/// let body = CreateForkOption { name: Some(String::new()) };  // wrong
/// ```
/* Block form too: CreateForkOption { name: Some(String::new()) } */
fn f(args: &Args) -> CreateForkOption {
    // Historically this said `name: Some(args.fork_name.clone().unwrap_or_default())`.
    CreateForkOption { name: args.fork_name.clone(), organization: None }
}
#[cfg(test)]
mod tests {
    fn fixture() -> CreateForkOption {
        CreateForkOption { name: Some(String::new()), organization: None }
    }
}
"""

_PROSE_CORRECT = "CreateForkOption { name: args.fork_name.clone(), organization: None }"
_PROSE_PLANTED = (
    "CreateForkOption { name: Some(args.fork_name.clone().unwrap_or_default()), organization: None }"
)



# A sparse PATCH body built by assignment, which is how `cmd/issue/shared.rs`'s
# hand-written patch types are actually used. Two of these four must fire and
# two must not: the receiver's TYPE decides, not the field name, because
# `out.title` and `ctx.body` are not request bodies at all.
_ASSIGN_FIXTURE = r"""
// Prose: `patch.title = Some(t.unwrap_or_default())` must not count.
fn a(t: Option<String>) -> IssuePatch {
    let mut patch = IssuePatch::default();
    patch.title = Some(t.clone().unwrap_or_default());   // FIRES
    patch
}
fn b(args: &Args) -> CreatePullRequestOption {
    let mut body = CreatePullRequestOption { title: args.title.clone(), ..Default::default() };
    body.body = Some(args.body.clone().unwrap_or_else(String::new));   // FIRES
    body
}
fn c(out: &mut Whatever, ctx: &mut Other, s: Option<String>) {
    out.title = Some(s.clone().unwrap_or_default());   // not a body
    ctx.body = Some(String::new());                    // not a body
}
fn d(args: &Args, current: &Repo) -> CreatePullRequestOption {
    CreatePullRequestOption {
        body: Some(args.body.clone().unwrap_or_else(|| current.body.clone())),   // meaningful
        ..Default::default()
    }
}
// `.or(Some(zero))` reaches the field as an Option, so it is not spelled `Some(` at the top
// level and the ordinary match skips it — while doing exactly what the check exists to stop.
// Found by planting it against the finished gate, which is the only way a hole like this shows.
fn e(args: &Args, source: &Repo) -> CreateForkOption {
    CreateForkOption {
        name: args.fork_name.clone().or(Some(String::new())),   // FIRES
        organization: args.org.clone().or_else(|| Some(String::new())),   // FIRES
    }
}
fn f(args: &Args, source: &Repo) -> CreateForkOption {
    CreateForkOption {
        // A real value, not a zero. Must not fire.
        name: args.fork_name.clone().or(Some(source.name.clone())),
        organization: args.org.clone(),
    }
}
"""


def _selftest_zero():
    """`(failures, summary)` for the zero-value classifier."""
    bad = []
    for want, cat, expr, why in _ZERO_FIXTURES:
        kind = zero_kind(expr)
        got = kind == "fallback" or (kind == "literal" and cat in ("string", "other"))
        if got != want:
            bad.append(
                "%s: %r -> %r (%s)" % ("MISSED" if want else "FALSE POSITIVE", expr, kind, why)
            )

    omit = {"CreateForkOption": {"name": "string", "organization": "string"}}
    # Prose must contribute nothing: comments are scrubbed and the `#[cfg(test)]`
    # fixture is stripped, so the only thing left is the real, correct literal.
    found = scan_text(read_text(_PROSE_FIXTURE), omit)
    if found:
        bad.append("prose fixture: counted %r — a comment or a cfg(test) fixture was read as code" % found)
    # ...and the same file with the defect actually present must be counted, so
    # the line above is proof of scrubbing and not proof of a dead scan.
    planted = _PROSE_FIXTURE.replace(_PROSE_CORRECT, _PROSE_PLANTED)
    if not scan_text(read_text(planted), omit):
        bad.append("a defect planted in the prose fixture was NOT counted")

    # The assignment form, and the type-resolution that keeps it honest.
    assign_omit = {
        "IssuePatch": {"title": "string", "body": "string"},
        "CreatePullRequestOption": {"title": "string", "body": "string"},
        "CreateForkOption": {"name": "string", "organization": "string"},
    }
    got = sorted(what for _, what in scan_text(read_text(_ASSIGN_FIXTURE), assign_omit))
    want = [
        # `.or(Some(zero))` / `.or_else(|| Some(zero))`: an Option reaching the field already
        # wrapped, so it is never spelled `Some(` at the top level.
        "CreateForkOption.name",
        "CreateForkOption.organization",
        "CreatePullRequestOption.body",
        "IssuePatch.title",
    ]
    if got != want:
        bad.append("assignment fixture: got %r, want %r" % (got, want))

    # The field set must really come from the code. If codegen stops
    # emitting `skip_serializing_if`, this gate measures nothing, and it should
    # say so rather than print a comfortable 0.
    omit_real = request_body_fields()
    missing = [t for t in ("IssuePatch", "LabelPatch", "CreateForkOption") if t not in omit_real]
    if missing:
        bad.append(
            "%s carry `skip_serializing_if` but are not in the derived set; the "
            "hand-written patch bodies in cmd/issue/shared.rs are covered on purpose" % missing
        )
    if len(omit_real) < 50:
        bad.append(
            "only %d request-body types found in the workspace: the check would "
            "silently measure nothing" % len(omit_real)
        )

    return bad, (
        "zero: %d expression fixtures, prose/cfg(test)/assignment fixtures, %d request-body types"
        % (len(_ZERO_FIXTURES), len(omit_real))
    )


# The plumbing scan is a set of regexes, but two of them read past the scrubbed
# text (the `FJO_` prefix, the `.as_str()` receiver) and every one has an owner
# exemption, so the same three properties are pinned as for `zero`: each
# pattern fires exactly once on a real use, prose and `#[cfg(test)]` never
# count, and the owning module is exempt from what it owns and from nothing
# else.
_PLUMBING_PROSE = r"""
//! Prompt through `support::interact`, never `inquire::Confirm` or `open::that(url)` directly,
//! and never build `Pipeline::new()` by hand, write `fn usage(`, or `ErrorKind::Usage(..)`.
/// ```
/// #[arg(long, value_parser = ["open", "closed"])]
/// if pr.state.as_str() == "open" { eprintln!("x") }
/// match run.conclusion.as_str() { _ => {} }
/// let v = std::env::var("FJO_TOKEN");
/// #[allow(dead_code)]
/// ```
/* Block form: inquire::Text::new("x"); open::with(u, b); */
fn messages() -> [&'static str; 4] {
    [
        "run with --yes; inquire::Confirm needs a terminal",
        "std::env::var("FJO_HOST") is read once, in env.rs",
        r#"#[allow(clippy::foo)] needs a reason, and so does Pipeline::new("#,
        "state.as_str() == "open" and eprintln!("..")",
    ]
}
#[cfg(test)]
mod tests {
    #[allow(clippy::unwrap_used)]
    fn fixture(pr: &Pr) {
        let _ = inquire::Confirm::new("ok?").prompt();
        let _ = open::that("https://example.com");
        let _ = Pipeline::new();
        let _ = Error::new(ErrorKind::Usage("x".into()));
        if pr.state.as_str() == "open" { eprintln!("open"); }
        let _ = std::env::var("FJO_TOKEN");
    }
}
"""

_PLUMBING_CODE = r"""
#[derive(clap::Args)]
pub struct Args {
    #[arg(long, value_parser = ["open", "closed"])]
    pub state: String,
}
#[allow(clippy::too_many_arguments)]
fn run(args: &Args, pr: &Pr, item: &Value, url: &str) -> Result<()> {
    let ok = inquire::Confirm::new("Delete?").prompt();
    open::that_detached(url)?;
    let p = Pipeline::new();
    let token = std::env::var("FJO_TOKEN");
    if pr.state.as_str() == "open" {
        eprintln!("already open");
    }
    match item["conclusion"]
        .as_str() {
        _ => {}
    }
    std::io::stderr().write_all(b"pick one")?;
    dbg!(ok);
    Err(Error::new(ErrorKind::Usage("pick one".into())))
}
fn usage(msg: &str) -> Error { todo() }
#[expect(dead_code)]
fn unused() {}
// Must NOT count: each is the sanctioned route, an unrelated name, or carries its reason.
#[allow(dead_code, reason = "kept for the next release")]
#[allow(
    clippy::large_enum_variant,
    reason = "boxed elsewhere",
)]
fn fine(kind: &Kind, name: &str, pr: &Pr) -> Result<()> {
    let home = std::env::var("HOME");
    let host = crate::env::var("FJO_HOST");
    if kind.as_str() == "dir" {}
    match name.as_str() { _ => {} }
    let n = pr.state.as_str().len();
    let o = reopen::that(1);
    match err.kind() {
        ErrorKind::Usage(m) | ErrorKind::Auth(m) => {}
        ErrorKind::Usage(m) if m.is_empty() => {}
        _ => {}
    }
    let ErrorKind::Usage(m) = err.kind() else { return Ok(()) };
    match (err.kind(), hint) {
        (ErrorKind::Usage(m), None) => {}
        ((ErrorKind::Usage(m), _), _) | _ => {}
    }
    match found {
        Some(ErrorKind::Usage(m)) => {}
        Err(Wrapped::Kind(ErrorKind::Usage(_))) | Ok(_) => {}
        _ => {}
    }
    let Err(ErrorKind::Usage(_)) = checked else { return Ok(()) };
    let (ErrorKind::Auth(m) | ErrorKind::Usage(m)) = kind else { return Ok(()) };
    if let ErrorKind::Auth(_) | ErrorKind::Usage(_) = kind {}
    let refused = matches!(e.kind(), ErrorKind::Usage(_));
    assert!(matches!(e, Wrapped::Kind(ErrorKind::Auth(_) | ErrorKind::Usage(_)) if refused));
    match step {
        Failed { kind: ErrorKind::Usage(m), .. } => {}
        [ErrorKind::Usage(m), ..] => {}
        _ => {}
    }
    let Some((ErrorKind::Usage(m), _)) = pair else { return Ok(()) };
    Err(usage("pick one"))
}
"""

_PLUMBING_WANT = sorted([
    "#[allow] without reason",
    "#[expect] without reason",
    "ErrorKind::Usage",
    "Pipeline::new",
    "dbg!",
    "eprintln!/eprint!",
    "fn usage",
    "inquire",
    "io::stderr",
    "match state.as_str()",
    "open::that/with",
    'state.as_str() == ".."',
    'std::env::var("FJO_',
    "value_parser = [",
])


# Each builds a usage error, though what follows a closing paren looks like a
# pattern's `|`: a call's argument, and a tuple beside `||`.
_PLUMBING_BUILT = [
    "    if refuse(ErrorKind::Usage(m)) | x {}",
    "    if refuse(ErrorKind::Usage(m)) || x {}",
    "    let t = (ErrorKind::Usage(m), y) || z;",
    # A variant's parens in expression position, and a call's in a match guard: built, though
    # a pattern's `=>` or `let` is near.
    "    let r = Some(ErrorKind::Usage(m));",
    "    return Err(Error::new(ErrorKind::Usage(m)));",
    "    match x { _ if refuse(ErrorKind::Usage(m)) => {} }",
    "    match x { _ => Some(ErrorKind::Usage(m)), }",
    "    let r = Some(refuse(ErrorKind::Usage(m))) else { return };",
    # A macro's first argument, or one of its guard, and a macro that takes no pattern.
    "    matches!(ErrorKind::Usage(m), Auth(_));",
    "    matches!(x, k if k == ErrorKind::Usage(m));",
    "    let all = vec![ErrorKind::Usage(m)];",
    "    let step = Failed { kind: ErrorKind::Usage(m), at };",
    "    let k = if x { ErrorKind::Usage(m) } else { y };",
]


# Other spellings of what the code fixture uses, each a whole file with one hit
# and the label it is counted under.
_PLUMBING_SPELLINGS = [
    ('use std::env;\nfn f() { env::var("FJO_HOST"); }', 'std::env::var("FJO_'),
    ('use std::{env, fs};\nfn f() { env::var_os("FJO_HOST"); }', 'std::env::var("FJO_'),
    ('use std::env::{self, var};\nfn f() { var("FJO_HOST"); }', 'std::env::var("FJO_'),
    ('use std::env as e;\nfn f() { e::var("FJO_HOST"); }', 'std::env::var("FJO_'),
    ('use std::env::*;\nfn f() { var_os("FJO_HOST"); }', 'std::env::var("FJO_'),
    ('fn f() { std::env::var_os("FJO_HOST"); }', 'std::env::var("FJO_'),
    ("use inquire as ask;\nfn f() { ask::Text::new(m); }", "inquire"),
    ("use inquire::{Confirm};\nfn f() { Confirm::new(m); }", "inquire"),
    ("use open as launch;\nfn f() { launch::that(u); }", "open::that/with"),
    ("use open::{that};\nfn f() { that(u); }", "open::that/with"),
    ("fn f() { use ErrorKind::*; g(Usage(m)) }", "ErrorKind::Usage"),
    ("use forgejo_core::error::ErrorKind::{self, Usage};\nfn f() { g(Usage(m)) }", "ErrorKind::Usage"),
    ("use forgejo_core::ErrorKind as K;\nfn f() { g(K::Usage(m)) }", "ErrorKind::Usage"),
    ("fn f() { r.map_err(ErrorKind::Usage).map_err(Error::new) }", "ErrorKind::Usage"),
    ('fn f() { if "open" == pr.state.as_str() {} }', 'state.as_str() == ".."'),
    ('fn f() { if v["state"].as_str() == Some("open") {} }', 'state.as_str() == ".."'),
    ('fn f() { if Some("open") != v["state"].as_str() {} }', 'state.as_str() == ".."'),
    ('fn f() { matches!(pr.state.as_str(), "open") }', "match state.as_str()"),
    ("use std::io::{self, Write};\nfn f() { writeln!(io::stderr(), m); }", "io::stderr"),
    ("use std::io::stderr;\nfn f() { writeln!(stderr(), m); }", "io::stderr"),
    ("#[cfg_attr(not(windows), allow(dead_code))]\nfn f() {}", "#[allow] without reason"),
    ("#[cfg_attr(not(windows), expect(dead_code))]\nfn f() {}", "#[expect] without reason"),
    ("fn f() { ::inquire::Text::new(m); }", "inquire"),
    ("fn f() { return ::inquire::Text::new(m); }", "inquire"),
    ("fn f() { inquire :: Text::new(m); }", "inquire"),
    ("fn f() { ::open::that(u); }", "open::that/with"),
    ("extern crate inquire as ask;\nfn f() { ask::Text::new(m); }", "inquire"),
    ("extern crate open;\nfn f() {}", "open::that/with"),
    ('extern crate std as s;\nfn f() { s::env::var("FJO_HOST"); }', 'std::env::var("FJO_'),
    ('fn f() { std::env::var(r"FJO_HOST"); }', 'std::env::var("FJO_'),
    ('fn f() { std::env::var(r#"FJO_HOST"#); }', 'std::env::var("FJO_'),
    ('fn f() { std :: env :: var("FJO_HOST"); }', 'std::env::var("FJO_'),
    ('use std::env;\nfn f() { env\n    ::var("FJO_HOST"); }', 'std::env::var("FJO_'),
    ("fn f() { let h = std::io::stderr; h(); }", "io::stderr"),
    ("fn f() { g(ErrorKind :: Usage(m)) }", "ErrorKind::Usage"),
    ('fn f() { if pr.state.as_deref() == Some("open") {} }', 'state.as_str() == ".."'),
    ('fn f() { if pr.state.as_str() == r#"open"# {} }', 'state.as_str() == ".."'),
    ('fn f() { if pr.state.as_str().eq("open") {} }', 'state.as_str() == ".."'),
    ('fn f() { if pr.state.eq("open") {} }', 'state.as_str() == ".."'),
    ('fn f() { if pr.state.as_deref().ne(&Some("open")) {} }', 'state.as_str() == ".."'),
    ('fn f() { match pr.state.as_deref() { Some("open") => {} _ => {} } }', "match state.as_str()"),
    ('fn f() { matches!(pr.state.as_deref(), Some("open") | None) }', "match state.as_str()"),
]

# The sanctioned routes and unrelated names near them: none counts.
_PLUMBING_FINE = [
    'use crate::env;\nfn f() { env::var("FJO_HOST"); }',
    'fn f() { crate :: env :: var("FJO_HOST"); crate::open::that(b); out.stderr; }',
    "use std::io::stderr;\nfn f(out: &Output) { g(&out.stderr); }",
    'fn f() { if kind.eq("open") {} if name.as_deref() == Some("open") {} }',
    'fn f() { match pr.state.as_deref() { Some(s) => g(s, "x"), None => {} } }',
    'fn f() { let state = pr.state.as_deref().unwrap_or(""); }',
    '#[expect(dead_code, reason = "until the next release")]\nfn f() {}',
    'use std::env;\nfn f() { env::var_os("PATH"); crate::env::var("FJO_HOST"); }',
    "use crate::cmd::open;\nuse reopen::that;\nfn f() { open::run(a); that(b); }",
    "use forgejo_core::error::ErrorKind;\nfn f() { use ErrorKind::*; match k { Auth(_) | Usage(_) => {} } }",
    "fn f() { Usage(m); Usage::new(m); }",
    'fn f() { if "dir" == entry.kind.as_str() {} matches!(name.as_str(), "x"); }',
    "use crate::output;\nfn f() { writeln!(output::stderr(), m); e.use_stderr(); }",
    '#[cfg_attr(not(windows), allow(dead_code, reason = "Windows only"))]\nfn f() {}',
    '#[cfg_attr(windows, path = "w.rs")]\nmod f;',
]


def _selftest_plumbing():
    """`(failures, summary)` for the shared-plumbing scan."""
    bad = []

    def scan(src, path):
        return sorted(what for _, what in scan_plumbing_text(read_text(src), src, path))

    found = scan(_PLUMBING_PROSE, "crates/fjo/src/cmd/demo.rs")
    if found:
        bad.append("prose fixture: counted %r -- a comment, a literal or cfg(test) was read as code" % found)

    # Prose and the real code in one file: exactly one hit per pattern, so the
    # zero above is proof of scrubbing, not proof of a dead scan.
    both = _PLUMBING_PROSE + _PLUMBING_CODE
    got = scan(both, "crates/fjo/src/cmd/demo.rs")
    if got != _PLUMBING_WANT:
        bad.append("code fixture: got %r, want %r" % (got, _PLUMBING_WANT))
    untested = [label for label, _, _ in _PLUMBING_SIMPLE if label not in _PLUMBING_WANT]
    if untested:
        bad.append("patterns with no fixture: %r" % untested)

    # A usage error built inside a call, or beside `||`, is a construction: the
    # walk climbs only through a tuple's parens, and only a lone `|` is an
    # or-pattern.
    for snippet in _PLUMBING_BUILT:
        got = scan("fn f() {\n%s\n}\n" % snippet, "crates/fjo/src/cmd/demo.rs")
        if got != ["ErrorKind::Usage"]:
            bad.append("built %r: got %r, want one ErrorKind::Usage" % (snippet, got))

    for src, label in _PLUMBING_SPELLINGS:
        got = scan(src, "crates/fjo/src/cmd/demo.rs")
        if got != [label]:
            bad.append("spelling %r: got %r, want one %r" % (src, got, label))
    for src in _PLUMBING_FINE:
        got = scan(src, "crates/fjo/src/cmd/demo.rs")
        if got:
            bad.append("sanctioned %r: got %r, want nothing" % (src, got))

    # Each owner is exempt from what it owns, and from nothing else.
    def but(*owned):
        return [l for l in _PLUMBING_WANT if l not in owned]

    owners = [
        ("crates/fjo/src/cmd/support/interact.rs", but("inquire", "open::that/with")),
        ("crates/fjo/src/cmd/support/machine.rs", but("Pipeline::new")),
        # Another file in `support` owns neither the prompt nor the pipeline.
        ("crates/fjo/src/cmd/support/targets.rs", _PLUMBING_WANT),
        ("crates/fjo/src/output/mod.rs", but("Pipeline::new", "io::stderr")),
        ("crates/fjo/src/args/mod.rs", but("value_parser = [")),
        ("crates/forgejo-core/src/error/mod.rs", [l for l in _PLUMBING_WANT if l not in ("ErrorKind::Usage", "fn usage")]),
        ("crates/fjo/src/env.rs", [l for l in _PLUMBING_WANT if l != 'std::env::var("FJO_']),
        ("crates/fjo/src/main.rs", but("eprintln!/eprint!", "io::stderr")),
        ("crates/xtask/src/main.rs", but("eprintln!/eprint!", "io::stderr")),
    ]
    for path, want in owners:
        got = scan(_PLUMBING_CODE, path)
        if got != sorted(want):
            bad.append("owner %s: got %r, want %r" % (path, got, sorted(want)))

    return bad, "plumbing: prose/code fixtures, %d patterns, %d spellings, %d owner cases" % (
        len(_PLUMBING_WANT),
        len(_PLUMBING_SPELLINGS) + len(_PLUMBING_FINE),
        len(owners),
    )


_SELFTESTS = {"zero": _selftest_zero, "plumbing": _selftest_plumbing}


def selftest(which=None) -> int:
    """Run one check's fixtures, or all of them. A failure means that check's
    count is not trustworthy, so the gate fails before it counts anything."""
    names = [which] if which else list(_SELFTESTS)
    failed = 0
    for name in names:
        bad, summary = _SELFTESTS[name]()
        for line in bad:
            sys.stderr.write("selftest: %s\n" % line)
        if bad:
            sys.stderr.write("selftest: %d failure(s); the %s scan is not trustworthy\n" % (len(bad), name))
            failed += 1
        else:
            print("selftest: ok (%s)" % summary)
    return 1 if failed else 0


def main(argv):
    if len(argv) > 1 and argv[1] == "selftest":
        if len(argv) > 2 and argv[2] not in _SELFTESTS:
            sys.stderr.write("usage: scan.py selftest [%s]\n" % "|".join(_SELFTESTS))
            return 2
        return selftest(argv[2] if len(argv) > 2 else None)
    if len(argv) < 2 or argv[1] not in CHECKS:
        sys.stderr.write("usage: scan.py {%s|selftest} [--list|--summary]\n" % "|".join(CHECKS))
        return 2
    hits = CHECKS[argv[1]]()
    if "--list" in argv[2:]:
        for path, lineno, what in hits:
            print("%s:%d: %s" % (path, lineno, what))
    elif "--summary" in argv[2:]:
        # Per-pattern counts, largest first: which kind of offender to drain.
        counts = {}
        for _, _, what in hits:
            counts[what] = counts.get(what, 0) + 1
        for what, n in sorted(counts.items(), key=lambda kv: (-kv[1], kv[0])):
            print("%5d  %s" % (n, what))
    else:
        print(len(hits))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
