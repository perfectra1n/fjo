//! Where a title and a body come from: `-b`, `-F`, `-e`.
//!
//! # The first line is the title
//!
//! `docs/porcelain-conventions.md` fixes it and `gh` does the same. Getting it wrong is
//! **silent**: the whole message becomes the title, the issue or pull request is created, and
//! nobody notices until someone reads a list of 400-character titles. Hence its own function,
//! its own type, and its own tests.
//!
//! Two implementations of this existed. They disagreed in two places, and each one had a
//! property the other lacked:
//!
//! | | tuple version (`issue`) | struct version (`repo`) |
//! | --- | --- | --- |
//! | a UTF-8 BOM | kept, so it became part of the title | stripped |
//! | CRLF inside the body | normalised to LF | kept, so every body line ended `\r` |
//!
//! Both are things real editors produce on Windows — Notepad writes a BOM, and almost
//! everything there writes CRLF — so the version kept here does both, and returns the struct,
//! because `None` and `Some("")` are worth being able to tell apart.

use std::io::Read;
use std::path::Path;

use forgejo_core::error::Result;

use crate::runtime::Runtime;

use super::usage;

/// A title and a body, however they were supplied.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TitleBody {
    pub title: Option<String>,
    pub body: Option<String>,
}

impl TitleBody {
    /// The whole text, for a comment: something with a body and no title.
    ///
    /// An editor session always splits off a first line as the title, and dropping it would lose
    /// the first line of what was written.
    pub fn into_text(self) -> Option<String> {
        match (self.title, self.body) {
            (Some(t), Some(b)) => Some(format!("{t}\n\n{b}")),
            (t, b) => t.or(b),
        }
    }

    /// The pair as plain strings, with an absent half becoming `""`.
    ///
    /// For the call sites that go straight into a request body where the API treats an empty
    /// string and an absent field alike.
    pub fn parts(self) -> (String, String) {
        (self.title.unwrap_or_default(), self.body.unwrap_or_default())
    }
}

/// Split what an editor session produced: **first line is the title, the rest is the body.**
///
/// The blank line conventionally following a title is swallowed, so `Title\n\nBody` does not
/// produce a body that starts with a newline. An abandoned session — saved empty, or all
/// whitespace — yields [`TitleBody::default`] rather than an object titled `""`.
pub fn split_editor_text(text: &str) -> TitleBody {
    let text = text.trim_start_matches('\u{feff}');
    let mut lines = text.lines();
    let title = lines.next().unwrap_or_default().trim();
    // `lines()` rather than `split_once('\n')`: it strips the `\r` of a CRLF file, so a body
    // written on Windows does not reach the server with a carriage return on every line.
    let rest = lines.collect::<Vec<_>>().join("\n");
    let body = rest.trim_matches('\n').trim_end();
    TitleBody {
        title: (!title.is_empty()).then(|| title.to_owned()),
        body: (!body.is_empty()).then(|| body.to_owned()),
    }
}

/// The template an editor session starts from.
pub fn editor_seed(title: &str, body: &str) -> String {
    format!("{title}\n\n{body}")
}

/// Read a value that may be in a file or on stdin. `-` means stdin.
///
/// The reader is a parameter so a test does not need a real stdin.
pub fn read_source(path: &Path, stdin: &mut dyn Read) -> Result<String> {
    if path == Path::new("-") {
        let mut buf = String::new();
        stdin.read_to_string(&mut buf).map_err(|e| usage(format!("could not read stdin: {e}")))?;
        return Ok(buf);
    }
    std::fs::read_to_string(path)
        .map_err(|e| usage(format!("could not read {}: {e}", path.display())))
}

/// [`read_source`], with the flag that named the path in the message.
///
/// `-` support is not a nicety: `pr create -F - <<'EOF'` and `… | fjo issue comment -F -` are
/// how bodies are supplied from a script, and a `-` read as a filename fails with
/// "No such file or directory: -".
pub fn read_flagged(flag: &str, path: &str, stdin: &mut dyn Read) -> Result<String> {
    if path == "-" {
        let mut buf = String::new();
        stdin
            .read_to_string(&mut buf)
            .map_err(|e| usage(format!("{flag} -: could not read stdin: {e}")))?;
        return Ok(buf);
    }
    std::fs::read_to_string(path).map_err(|e| usage(format!("{flag} {path}: {e}")))
}

/// `-b/--body`, `-F/--body-file`, `-e/--editor` — the three ways to supply prose.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct BodyOpts {
    /// Body text
    #[arg(short = 'b', long, value_name = "TEXT")]
    pub body: Option<String>,

    /// Read the body from a file; `-` reads stdin
    #[arg(short = 'F', long = "body-file", value_name = "FILE", conflicts_with = "body")]
    pub body_file: Option<String>,

    /// Open the editor (see `fjo help environment`); the first line becomes the title and the
    /// rest the body
    #[arg(short = 'e', long, conflicts_with_all = ["body", "body_file"])]
    pub editor: bool,
}

impl BodyOpts {
    /// Resolve to a title/body pair. `template` seeds an editor session.
    ///
    /// Only `--editor` can produce a title, and it always may: that is the documented contract of
    /// the flag, and it is why this returns a pair rather than just a body.
    pub fn resolve(&self, rt: &Runtime, template: &str) -> Result<TitleBody> {
        if let Some(b) = &self.body {
            return Ok(TitleBody { title: None, body: Some(b.clone()) });
        }
        if let Some(path) = &self.body_file {
            let body = read_flagged("--body-file", path, &mut std::io::stdin())?;
            return Ok(TitleBody { title: None, body: Some(body) });
        }
        if self.editor {
            let text = edit(rt, template)?;
            return Ok(split_editor_text(&text));
        }
        Ok(TitleBody::default())
    }
}

/// Open the configured editor on `seed` (a markdown body) and return what came back.
pub fn edit(rt: &Runtime, seed: &str) -> Result<String> {
    super::interact::edit_text(&command(rt)?, seed, "md")
}

/// The editor to run, by the one order every editor in fjo uses: fjo's own settings, then git's
/// documented order (`git help var`, `GIT_EDITOR`):
///
/// `FJO_EDITOR` → `fjo config get editor` → `GIT_EDITOR` → `git config core.editor` → `VISUAL`
/// → `EDITOR` → `vi` (`notepad` on Windows).
pub fn command(rt: &Runtime) -> Result<Editor> {
    EditorChoice::of(rt).resolve(rt.git())
}

/// Where the editor command came from, one link of the chain on [`command`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorSource {
    FjoEditor,
    /// `editor` in `config.toml`.
    Config,
    GitEditor,
    /// `git config core.editor`.
    CoreEditor,
    Visual,
    Editor,
    /// Nothing named one: `vi`, or `notepad` on Windows.
    PlatformDefault,
}

impl EditorSource {
    /// Whether someone chose this editor for fjo or for git, deliberately enough to run it with
    /// no terminal at all (it may be `code --wait`).
    ///
    /// `FJO_EDITOR`, `editor` in config.toml and `GIT_EDITOR` are each set for this purpose.
    /// `core.editor` counts too: it lives in a git config file someone wrote by hand or with
    /// `git config`, for exactly this job, and CI images do not ship one. `VISUAL` and `EDITOR`
    /// do not count: they are exported wholesale by shell profiles and CI images, usually naming
    /// a terminal editor, so finding them says nothing about whether a terminal-less run is
    /// wanted. The platform default never counts: `vi` with no terminal can only hang or fail
    /// obscurely.
    pub fn is_chosen(self) -> bool {
        match self {
            Self::FjoEditor | Self::Config | Self::GitEditor | Self::CoreEditor => true,
            Self::Visual | Self::Editor | Self::PlatformDefault => false,
        }
    }
}

/// An editor to open: the command, where it came from, and whether the host's configuration
/// turned prompting off — which stops an editor as it stops a prompt
/// ([`super::interact::editor_allowed`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Editor {
    command: String,
    source: EditorSource,
    prompt_disabled: bool,
}

impl Editor {
    pub fn command(&self) -> &str {
        &self.command
    }

    pub fn source(&self) -> EditorSource {
        self.source
    }

    pub fn prompt_disabled(&self) -> bool {
        self.prompt_disabled
    }

    /// A chosen editor with no configuration behind it, for tests.
    #[cfg(test)]
    pub fn plain(command: &str) -> Self {
        Self {
            command: command.to_owned(),
            source: EditorSource::FjoEditor,
            prompt_disabled: false,
        }
    }
}

/// The editor resolution, split so the `git` half runs only when an editor is really opened:
/// building one costs no subprocess, which matters to a command (`issue list`) that carries one
/// in case it needs it and almost never does.
///
/// `core.editor` is consulted here rather than in `forgejo_core::config` because it is the one link
/// in the chain that needs a `GitCtx`, and `Config` deliberately does not depend on git.
#[derive(Debug, Clone)]
pub struct EditorChoice {
    /// `FJO_EDITOR`, the configured editor, `GIT_EDITOR`: what outranks `core.editor`.
    explicit: Option<(String, EditorSource)>,
    /// `VISUAL` → `EDITOR` → the platform default: what `core.editor` outranks.
    fallback: (String, EditorSource),
    /// The host's `prompt = "disabled"`.
    prompt_disabled: bool,
}

impl EditorChoice {
    pub fn of(rt: &Runtime) -> Self {
        let host = Some(rt.host().as_str());
        Self {
            prompt_disabled: rt.config().prompt(host) == forgejo_core::config::Prompt::Disabled,
            ..Self::from(&crate::env::PROCESS, rt.config().editor(host))
        }
    }

    /// The chain from an environment and the configured editor, minus the `core.editor` link
    /// [`EditorChoice::resolve`] adds.
    fn from(env: &dyn forgejo_core::config::Env, configured: Option<String>) -> Self {
        let set = |name: &str, source| {
            env.get(name).filter(|e| !e.trim().is_empty()).map(|e| (e, source))
        };
        let explicit = set("FJO_EDITOR", EditorSource::FjoEditor)
            .or(configured.filter(|e| !e.trim().is_empty()).map(|e| (e, EditorSource::Config)))
            .or_else(|| set("GIT_EDITOR", EditorSource::GitEditor));
        let fallback = set("VISUAL", EditorSource::Visual)
            .or_else(|| set("EDITOR", EditorSource::Editor))
            .unwrap_or_else(|| {
                let default = if cfg!(windows) { "notepad" } else { "vi" };
                (default.to_owned(), EditorSource::PlatformDefault)
            });
        Self { explicit, fallback, prompt_disabled: false }
    }

    /// A fixed editor, for tests.
    #[cfg(test)]
    pub fn fixed(command: &str) -> Self {
        Self {
            explicit: Some((command.to_owned(), EditorSource::FjoEditor)),
            fallback: (command.to_owned(), EditorSource::FjoEditor),
            prompt_disabled: false,
        }
    }

    /// The command to run, reading `core.editor` from `git` only if nothing outranks it.
    pub fn resolve(&self, git: &dyn forgejo_core::context::GitCtx) -> Result<Editor> {
        let (command, source) = match &self.explicit {
            Some(e) => e.clone(),
            None => match git.config_get("core.editor")? {
                Some(e) if !e.trim().is_empty() => (e, EditorSource::CoreEditor),
                _ => self.fallback.clone(),
            },
        };
        Ok(Editor { command, source, prompt_disabled: self.prompt_disabled })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: every command that might edit spawning `git config core.editor` up
    /// front. The git half of the resolution runs only when an editor is opened, and not at all
    /// when `FJO_EDITOR` or the configuration already decided.
    #[test]
    fn the_editor_asks_git_only_when_it_must() {
        use forgejo_core::context::git::FakeGit;
        let git = FakeGit::repo().with_config("core.editor", "hx");
        let explicit = EditorChoice {
            explicit: Some(("nano".into(), EditorSource::FjoEditor)),
            fallback: ("vi".into(), EditorSource::PlatformDefault),
            prompt_disabled: false,
        };
        assert_eq!(explicit.resolve(&git).unwrap().command(), "nano");
        let open = EditorChoice {
            explicit: None,
            fallback: ("vi".into(), EditorSource::PlatformDefault),
            prompt_disabled: false,
        };
        assert_eq!(open.resolve(&git).unwrap().command(), "hx");
        assert_eq!(open.resolve(&git).unwrap().source(), EditorSource::CoreEditor);
        let default = open.resolve(&FakeGit::repo()).unwrap();
        assert_eq!((default.command(), default.source()), ("vi", EditorSource::PlatformDefault));
        assert!(!default.source().is_chosen(), "the default is nobody's choice");
    }

    /// The documented order, link by link: each source wins over everything after it.
    #[test]
    fn the_editor_order_is_fjo_then_git_then_the_environment() {
        use forgejo_core::config::MapEnv;
        use forgejo_core::context::git::FakeGit;
        let git = FakeGit::repo().with_config("core.editor", "core");
        let all = MapEnv::new()
            .with("FJO_EDITOR", "fjo-env")
            .with("GIT_EDITOR", "git-env")
            .with("VISUAL", "visual")
            .with("EDITOR", "editor");
        let pick = |env: &MapEnv, configured: Option<&str>, git: &FakeGit| {
            EditorChoice::from(env, configured.map(str::to_owned))
                .resolve(git)
                .unwrap()
                .command()
                .to_owned()
        };
        assert_eq!(pick(&all, Some("config"), &git), "fjo-env");
        let no_fjo = all.clone().with("FJO_EDITOR", "");
        assert_eq!(pick(&no_fjo, Some("config"), &git), "config");
        assert_eq!(pick(&no_fjo, None, &git), "git-env");
        let no_git_env = no_fjo.clone().with("GIT_EDITOR", "");
        assert_eq!(pick(&no_git_env, None, &git), "core");
        assert_eq!(pick(&no_git_env, None, &FakeGit::repo()), "visual");
        let no_visual = no_git_env.clone().with("VISUAL", "");
        assert_eq!(pick(&no_visual, None, &FakeGit::repo()), "editor");
        let platform = if cfg!(windows) { "notepad" } else { "vi" };
        assert_eq!(pick(&MapEnv::new(), None, &FakeGit::repo()), platform);
    }

    /// Bug this prevents: treating the whole editor buffer as the title, or as the body. The
    /// convention is fixed — first line is the title — and it is silent when broken.
    #[test]
    fn the_editors_first_line_is_the_title() {
        let tb = split_editor_text("Add the thing\n\nBecause the thing\nwas missing.\n");
        assert_eq!(tb.title.as_deref(), Some("Add the thing"));
        assert_eq!(tb.body.as_deref(), Some("Because the thing\nwas missing."));

        let tb = split_editor_text("Fix the thing\n\nIt is broken.\n\nBadly.\n");
        assert_eq!(tb.clone().parts().0, "Fix the thing");
        assert_eq!(tb.parts().1, "It is broken.\n\nBadly.");
    }

    #[test]
    fn a_one_line_editor_buffer_is_a_title_with_no_body() {
        let tb = split_editor_text("Just a title");
        assert_eq!(tb.title.as_deref(), Some("Just a title"));
        assert_eq!(tb.body, None);
        assert_eq!(split_editor_text("Just a title\n").parts(), ("Just a title".into(), "".into()));
    }

    /// An abandoned editor session (saved empty) must not produce an issue titled "".
    #[test]
    fn an_empty_editor_buffer_yields_nothing() {
        assert_eq!(split_editor_text("   \n\n  \n"), TitleBody::default());
        assert_eq!(split_editor_text(""), TitleBody::default());
    }

    /// A UTF-8 BOM is what several Windows editors write. Left in place it becomes part of the
    /// title, invisibly. One of the two implementations this replaced did exactly that.
    #[test]
    fn a_byte_order_mark_is_not_part_of_the_title() {
        let tb = split_editor_text("\u{feff}Title\n\nbody");
        assert_eq!(tb.title.as_deref(), Some("Title"));
    }

    /// The other half of the same story: a CRLF file must not leave a carriage return on the
    /// end of every body line, which is what the struct-returning implementation did.
    #[test]
    fn a_crlf_buffer_does_not_carry_carriage_returns_into_the_body() {
        let tb = split_editor_text("Title\r\n\r\nfirst\r\nsecond\r\n");
        assert_eq!(tb.title.as_deref(), Some("Title"));
        assert_eq!(tb.body.as_deref(), Some("first\nsecond"));
    }

    #[test]
    fn a_dash_reads_stdin_and_a_flag_names_itself_in_the_error() {
        let mut stdin: &[u8] = b"from a pipe";
        assert_eq!(read_flagged("-F/--body-file", "-", &mut stdin).unwrap(), "from a pipe");
        let e = read_flagged("-F/--body-file", "/nope/nothing", &mut std::io::empty()).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("-F/--body-file"), "{e}");

        let mut stdin: &[u8] = b"key material";
        assert_eq!(read_source(Path::new("-"), &mut stdin).unwrap(), "key material");
    }
}
