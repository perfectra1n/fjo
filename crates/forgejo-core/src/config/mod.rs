//! On-disk configuration: preferences ([`Config`]), identity ([`hosts::Hosts`]), and
//! credentials ([`secrets`]).
//!
//! Two files, deliberately separate, following `gh`:
//!
//! * `config.toml` — preferences. Non-secret, safe to commit to a dotfiles repo, safe to
//!   print in a bug report.
//! * `hosts.toml` — identity, and *possibly* tokens when the file credential store is in
//!   use. Mode 0600, never printed.
//!
//! Keeping them apart means `fjo config list` can be pasted into an issue without a
//! redaction pass, which is the whole reason `gh` splits them too.

pub mod hosts;
mod instance;
mod save;
pub mod secrets;
pub mod settings;
pub mod signed;
mod unasked;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::error::render::Command;
use crate::error::{Error, ErrorKind, Result, WarningFix, local_failure, usage};
use crate::types::HttpTimeout;

pub use hosts::longest_subpath_prefix;
pub use hosts::{
    HostEntry, HostFlag, HostKey, HostPart, Hosts, Login, NamedHost, Origin, SavedTwice,
};
pub use instance::Instance;
pub use save::Unsaveable;
pub use secrets::{
    CredStore, CredentialStore, Credentials, EnvSecrets, Grant, STORE_VAR, Slot, Token,
};
pub use settings::{
    EnvVarName, HeaderKey, HeaderSpec, HeaderValueSpec, Headers, Insecure, InstanceKey,
    InstanceSettings, PemPath, SshHost,
};

pub use signed::{SignerKey, StoredSigner};

/// The preferences file, relative to the config directory.
pub const CONFIG_FILE: &str = "config.toml";
/// The identity file, relative to the config directory.
pub const HOSTS_FILE: &str = "hosts.toml";

// ---------------------------------------------------------------------------- environment

/// Read-only access to the process environment.
///
/// This is a trait rather than direct [`std::env::var`] calls for one hard reason: in Rust
/// 2024 `std::env::set_var` is `unsafe`, because mutating the environment races with any
/// other thread reading it. Tests that need `FJO_TOKEN` or `FORGEJO_REPO` set therefore
/// cannot set them for real without being both unsafe and order-dependent under
/// `cargo test`'s thread pool. Injecting a [`MapEnv`] instead makes every test hermetic and
/// parallel-safe.
///
/// Most variables treat **empty as unset** ([`Env::get`]): `FORGEJO_TOKEN=` in a CI script is one
/// someone forgot to populate, not a request to authenticate with the empty string. A few mean
/// something by being set to nothing — `PAGER=` turns paging off, `LESS=` is a deliberate empty
/// option set — and ask [`Env::presence`] instead, which keeps the difference.
pub trait Env {
    /// Whether `key` is unset, set to nothing, or set to a value. The one method an
    /// implementation provides; the others are derived from it.
    fn presence(&self, key: &str) -> Presence;

    /// `key`'s value, with an empty variable counted as unset — and one that is not valid
    /// UTF-8 too: no token, URL or name is made of such bytes, and a lossy copy would be wrong.
    fn get(&self, key: &str) -> Option<String> {
        self.presence(key).into_value()
    }

    /// `key`'s value as the operating system has it, for a variable that names a path
    /// (`FJO_CONFIG_DIR`, `XDG_*`): a path need not be UTF-8, and dropping one that is not would
    /// silently put the configuration somewhere else. Empty still counts as unset.
    fn get_os(&self, key: &str) -> Option<std::ffi::OsString> {
        self.presence(key).into_os()
    }
}

/// What [`Env::presence`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Presence {
    Unset,
    /// Set, to the empty string.
    Empty,
    /// Set, to something non-empty.
    Value(String),
    /// Set, to something non-empty that is not valid UTF-8. Kept as it is, for a path.
    NotUnicode(std::ffi::OsString),
}

impl Presence {
    pub fn of(value: Option<std::ffi::OsString>) -> Self {
        match value {
            None => Self::Unset,
            Some(v) if v.is_empty() => Self::Empty,
            Some(v) => v.into_string().map_or_else(Self::NotUnicode, Self::Value),
        }
    }

    pub fn is_unset(&self) -> bool {
        matches!(self, Self::Unset)
    }

    /// The value, if there is a non-empty UTF-8 one. See [`Env::get`].
    pub fn into_value(self) -> Option<String> {
        match self {
            Self::Value(v) => Some(v),
            Self::Unset | Self::Empty | Self::NotUnicode(_) => None,
        }
    }

    /// The value as the operating system has it, if there is a non-empty one. See
    /// [`Env::get_os`].
    pub fn into_os(self) -> Option<std::ffi::OsString> {
        match self {
            Self::Value(v) => Some(v.into()),
            Self::NotUnicode(v) => Some(v),
            Self::Unset | Self::Empty => None,
        }
    }
}

/// The real process environment.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemEnv;

impl Env for SystemEnv {
    fn presence(&self, key: &str) -> Presence {
        Presence::of(std::env::var_os(key))
    }
}

/// A fixed environment for tests.
#[derive(Debug, Clone, Default)]
pub struct MapEnv(BTreeMap<String, std::ffi::OsString>);

impl MapEnv {
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with(mut self, key: &str, value: &str) -> Self {
        self.0.insert(key.to_owned(), value.into());
        self
    }

    /// A value as the operating system may have it, not necessarily UTF-8.
    #[must_use]
    pub fn with_os(mut self, key: &str, value: impl Into<std::ffi::OsString>) -> Self {
        self.0.insert(key.to_owned(), value.into());
        self
    }
}

impl Env for MapEnv {
    fn presence(&self, key: &str) -> Presence {
        Presence::of(self.0.get(key).cloned())
    }
}

// --------------------------------------------------------------------------------- paths

/// Where `config.toml` and `hosts.toml` live.
///
/// Resolution order — `$FJO_CONFIG_DIR`, then `$XDG_CONFIG_HOME/fjo`, then the platform
/// default via `etcetera`'s *base* strategy. The base strategy (not the native one) is
/// correct for a CLI: on macOS it yields `~/.config` rather than
/// `~/Library/Application Support`, which is what every other command-line tool a user has
/// installed does, and what `gh` does.
///
/// `$XDG_CONFIG_HOME` is honoured explicitly rather than left to `etcetera` so that it also
/// works on Windows, where someone running under MSYS/Git-Bash may well have set it.
pub fn config_dir(env: &dyn Env) -> Result<PathBuf> {
    config_dir_from(env).map(|(dir, _)| dir)
}

/// What chose [`config_dir`]'s answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigDirSource {
    /// `$FJO_CONFIG_DIR`.
    FjoConfigDir,
    /// `$XDG_CONFIG_HOME/fjo`.
    XdgConfigHome,
    /// The platform's own configuration directory.
    Platform,
}

impl ConfigDirSource {
    /// `$FJO_CONFIG_DIR`, `$XDG_CONFIG_HOME`, `the platform default`: as a report names it.
    pub const fn describe(self) -> &'static str {
        match self {
            Self::FjoConfigDir => "$FJO_CONFIG_DIR",
            Self::XdgConfigHome => "$XDG_CONFIG_HOME",
            Self::Platform => "the platform default",
        }
    }
}

/// [`config_dir`], and what chose it.
pub fn config_dir_from(env: &dyn Env) -> Result<(PathBuf, ConfigDirSource)> {
    if let Some(dir) = env.get_os("FJO_CONFIG_DIR") {
        return Ok((PathBuf::from(dir), ConfigDirSource::FjoConfigDir));
    }
    if let Some(dir) = env.get_os("XDG_CONFIG_HOME") {
        return Ok((PathBuf::from(dir).join("fjo"), ConfigDirSource::XdgConfigHome));
    }
    let base = etcetera::choose_base_strategy().map_err(|e| {
        usage(format!("cannot locate a configuration directory ({e}); set FJO_CONFIG_DIR"))
    })?;
    Ok((etcetera::BaseStrategy::config_dir(&base).join("fjo"), ConfigDirSource::Platform))
}

/// The error for `text`, read from `path`, that the TOML parser refused with `e`: the file,
/// the line and column, and what is wrong there, never anything of the value.
///
/// Never the parser's own rendering, which quotes the broken line, and never its message once a
/// value is spanned: a token in a config file sits on some line, and the message quotes a value
/// of the wrong type as the parser *decoded* it (escapes resolved, then re-escaped for display),
/// so no comparison with the text in the file can find every form it takes. What is said
/// instead is fjo's own words for the kind of error ([`unechoed`]). With nothing spanned there is
/// no value to echo, and the message, masked, is all there is to go on.
pub(crate) fn invalid_toml(path: &Path, text: &str, e: &toml::de::Error) -> Error {
    let span = e.span().map(|s| s.start.min(text.len())..s.end.min(text.len()));
    let at = span.as_ref().and_then(|s| text.get(..s.start)).map(|before| {
        let line = before.matches('\n').count() + 1;
        let column = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
        format!("line {line}, column {column}: ")
    });
    let spanned = span.and_then(|s| text.get(s)).unwrap_or_default();
    let what = if spanned.trim().is_empty() {
        crate::http::redact::text(e.message(), &[])
    } else {
        unechoed(e.message())
    };
    usage(format!("{} is not valid TOML: {}{what}", path.display(), at.unwrap_or_default()))
}

/// What is wrong at a spanned value, in words that carry nothing of it: the kind of error, read
/// from the fixed opening serde and the TOML parser give each kind.
///
/// A kind whose message can quote a value (`invalid type: string "…"`, `unknown variant `…``)
/// is said in fjo's words, and so is any message not recognised here. A kind that names a key
/// keeps the key, which is not a secret, in backticks, when it is a bare key. A syntax error is the parser's own
/// sentence, which is fixed text and the tokens it expected, never anything from the file.
fn unechoed(message: &str) -> Cow<'static, str> {
    /// How a kind of error is said.
    enum Said {
        /// In these words, and nothing of the message.
        Words(&'static str),
        /// In these words, then the key the message names.
        Key(&'static str),
        /// As the parser said it.
        Syntax,
    }
    use Said::{Key, Syntax, Words};
    // Order matters where one opening starts another: serde's `invalid value: …` before the
    // parser's other `invalid …`, and `missing field` before its other `missing …`.
    const KINDS: &[(&str, Said)] = &[
        ("invalid type", Words("a value of the wrong type")),
        ("invalid value", Words("invalid value")),
        ("invalid length", Words("a list of the wrong length")),
        ("unknown variant", Words("a value that is not one of the accepted ones")),
        ("missing field", Key("a key that must be set is missing:")),
        ("unknown field", Key("a key fjo does not know:")),
        ("duplicate field", Key("a key given twice:")),
        ("duplicate key", Words("a key given twice")),
        ("invalid ", Syntax),
        ("missing ", Syntax),
        ("unclosed ", Syntax),
        ("unexpected ", Syntax),
        ("extra ", Syntax),
        ("expected ", Syntax),
        ("key with no value", Syntax),
        ("keys cannot be ", Syntax),
        ("unquoted keys cannot be empty", Syntax),
        ("string values must be quoted", Syntax),
        ("carriage return must be followed by newline", Syntax),
        ("integers with a radix cannot be signed", Syntax),
        ("radix must be lowercase", Syntax),
        ("redundant ", Syntax),
        ("too few unicode value digits", Syntax),
        ("`_` may only go between digits", Syntax),
        ("cannot recurse further", Syntax),
        ("recursion limit", Syntax),
    ];
    let Some((opening, said)) = KINDS.iter().find(|(opening, _)| message.starts_with(opening))
    else {
        return "invalid value".into();
    };
    match said {
        Words(words) => (*words).into(),
        Syntax => crate::http::redact::text(message, &[]).into_owned().into(),
        Key(words) => match key_named(&message[opening.len()..]).filter(|k| is_bare_key(k)) {
            Some(key) => format!("{words} `{key}`").into(),
            None => words.trim_end_matches(':').to_owned().into(),
        },
    }
}

/// Whether `key` is a TOML bare key (`A-Za-z0-9_-`, not empty): the only keys an error shows,
/// because a quoted key can hold anything, an escape sequence for the terminal included.
fn is_bare_key(key: &str) -> bool {
    !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The key serde names after a kind's opening: `` `name` `` in `` missing field `name` `` and
/// in `` unknown field `name`, expected one of … ``.
fn key_named(rest: &str) -> Option<&str> {
    let rest = rest.strip_prefix(" `")?;
    rest.split_once("`, ").map_or_else(|| rest.strip_suffix('`'), |(key, _)| Some(key))
}

// ------------------------------------------------------------------------------ prefs

/// Whether interactive prompting is allowed.
///
/// A separate setting from "is stdout a TTY" on purpose: a user may be at a terminal and
/// still want every command to fail rather than block waiting for an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Prompt {
    #[default]
    Enabled,
    Disabled,
}

/// When to emit ANSI colour. `NO_COLOR` / `CLICOLOR_FORCE` are handled by the output layer;
/// this is the persisted preference it consults.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorPref {
    #[default]
    Auto,
    Always,
    Never,
}

macro_rules! str_enum {
    ($ty:ty, $( $variant:ident => $text:literal ),+ $(,)?) => {
        impl $ty {
            pub const fn as_str(self) -> &'static str {
                match self { $( <$ty>::$variant => $text ),+ }
            }
            /// The accepted values, in the order `--help` should list them.
            pub const VALUES: &'static [&'static str] = &[ $( $text ),+ ];
        }
        impl std::fmt::Display for $ty {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }
        impl std::str::FromStr for $ty {
            type Err = ();
            fn from_str(s: &str) -> std::result::Result<Self, ()> {
                match s.trim().to_ascii_lowercase().as_str() {
                    $( $text => Ok(<$ty>::$variant), )+
                    _ => Err(()),
                }
            }
        }
    };
}

/// How fjo writes the remotes it creates (`repo clone`, `repo fork`, `repo create`): the
/// `git_protocol` preference. `--ssh` / `--https` on those commands override it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GitProtocol {
    #[default]
    Https,
    Ssh,
}

/// Whether shell completion may ask the instance for values (issue numbers, labels, branches):
/// the `api_completion` preference. Values from `hosts.toml`, `config.toml` and git complete
/// either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ApiCompletion {
    #[default]
    Enabled,
    Disabled,
}

str_enum!(Prompt, Enabled => "enabled", Disabled => "disabled");
str_enum!(ApiCompletion, Enabled => "enabled", Disabled => "disabled");
str_enum!(GitProtocol, Https => "https", Ssh => "ssh");
str_enum!(ColorPref, Auto => "auto", Always => "always", Never => "never");

/// A preference in `config.toml`, settable globally or per host (`[hosts."<h>"]`).
///
/// `aliases` is deliberately absent: it is a table, not a scalar, and is reached through
/// [`Config::aliases`] / [`Config::set_alias`] instead of `config set`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PrefKey {
    ApiCompletion,
    Browser,
    Color,
    CredentialStore,
    Editor,
    GitProtocol,
    HttpTimeout,
    OauthClientId,
    Pager,
    Prompt,
}

impl PrefKey {
    /// Every preference, in the order `config list` shows them.
    pub const ALL: &'static [Self] = &[
        Self::ApiCompletion,
        Self::Browser,
        Self::Color,
        Self::CredentialStore,
        Self::Editor,
        Self::GitProtocol,
        Self::HttpTimeout,
        Self::OauthClientId,
        Self::Pager,
        Self::Prompt,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ApiCompletion => "api_completion",
            Self::Browser => "browser",
            Self::Color => "color",
            Self::CredentialStore => "credential_store",
            Self::Editor => "editor",
            Self::GitProtocol => "git_protocol",
            Self::HttpTimeout => "http_timeout",
            Self::OauthClientId => "oauth_client_id",
            Self::Pager => "pager",
            Self::Prompt => "prompt",
        }
    }
}

impl std::fmt::Display for PrefKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Recognized preference keys, following `gh`'s vocabulary wherever `gh` has one: the names of
/// [`PrefKey::ALL`], for callers that want strings.
pub const KEYS: &[&str] = &[
    "api_completion",
    "browser",
    "color",
    "credential_store",
    "editor",
    "git_protocol",
    "http_timeout",
    "oauth_client_id",
    "pager",
    "prompt",
];

/// Any key `fjo config` reads or writes: a preference in `config.toml`, or an instance setting
/// on a host in `hosts.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Key {
    Pref(PrefKey),
    Instance(InstanceKey),
}

impl Key {
    /// Every key: preferences, then instance settings.
    pub fn all() -> impl Iterator<Item = Self> {
        PrefKey::ALL
            .iter()
            .copied()
            .map(Self::Pref)
            .chain(InstanceKey::ALL.iter().copied().map(Self::Instance))
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pref(k) => k.as_str(),
            Self::Instance(k) => k.as_str(),
        }
    }
}

impl std::fmt::Display for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Key {
    type Err = crate::error::Error;

    /// An unknown key is a usage error listing every key, preferences and instance settings
    /// apart: a user who mistyped `credentials_store` needs to see `credential_store`.
    fn from_str(s: &str) -> Result<Self> {
        let name = s.trim();
        Self::all().find(|k| k.as_str() == name).ok_or_else(|| {
            let names =
                |keys: &mut dyn Iterator<Item = &'static str>| keys.collect::<Vec<_>>().join(", ");
            usage(format!(
                "unknown config key {name:?}; preferences: {}; instance settings (with --host): {}",
                names(&mut PrefKey::ALL.iter().map(|k| k.as_str())),
                names(&mut InstanceKey::ALL.iter().map(|k| k.as_str())),
            ))
        })
    }
}

// ------------------------------------------------------------------------------- Config

/// Preferences, backed by `config.toml`.
///
/// Held as a `toml::Table` rather than a typed struct so that **keys we do not recognise
/// survive a round-trip**. A user on a newer `fjo` who runs an older one — a stale copy in
/// `~/.local/bin`, a distro package a release behind — must not have their settings silently
/// deleted by the next `fjo config set`. Unknown keys are reported by
/// [`Config::unknown_keys`] so the caller can warn instead.
///
/// The cost of this choice is that comments and formatting are not preserved (that would
/// need `toml_edit`). Documented, and cheap next to eating someone's config.
#[derive(Debug, Clone)]
pub struct Config {
    dir: PathBuf,
    path: PathBuf,
    table: toml::Table,
    /// `table` as it was read or last saved: what differs is what a save applies.
    loaded: toml::Table,
    /// The per-host sections [`Config::for_hosts`] found to be about another address than the
    /// host of that name is reached at.
    elsewhere: Vec<String>,
}

impl Config {
    /// Loads `config.toml` from the resolved config directory.
    pub fn load(env: &dyn Env) -> Result<Self> {
        Self::load_from_dir(&config_dir(env)?)
    }

    /// Loads `config.toml` from an explicit directory.
    ///
    /// A missing file yields defaults and is **never** an error: a fresh install has no
    /// config, and `fjo --version` must not fail because of that. A file that exists but
    /// does not parse *is* an error — silently ignoring it would mean quietly discarding
    /// settings the user believes are in effect.
    pub fn load_from_dir(dir: &Path) -> Result<Self> {
        let path = dir.join(CONFIG_FILE);
        let table = Self::read(&path)?;
        let loaded = table.clone();
        Ok(Self { dir: dir.to_owned(), path, table, loaded, elsewhere: Vec::new() })
    }

    fn read(path: &Path) -> Result<toml::Table> {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).map_err(|e| invalid_toml(path, &text, &e)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(toml::Table::new()),
            Err(e) => {
                Err(crate::error::local_failure(&format!("cannot read {}", path.display()), e))
            }
        }
    }

    /// An empty in-memory config rooted at `dir`. Used by tests and by `fjo config init`.
    pub fn empty_at(dir: &Path) -> Self {
        Self {
            dir: dir.to_owned(),
            path: dir.join(CONFIG_FILE),
            table: toml::Table::new(),
            loaded: toml::Table::new(),
            elsewhere: Vec::new(),
        }
    }

    /// Leave out of every reading the sections written with a scheme fjo does not reach that
    /// host over: `[hosts."http://git.example.org"]` says nothing of the instance `hosts` has at
    /// `https://git.example.org`, as `--host http://git.example.org` does not name it either. A
    /// host's name alone cannot tell the two apart, so the hosts are asked. The section stays in
    /// the file.
    pub fn for_hosts(&mut self, hosts: &Hosts) {
        let sections = self.table.get("hosts").and_then(toml::Value::as_table);
        let names = sections.into_iter().flat_map(toml::Table::keys);
        self.elsewhere = names.filter(|n| hosts.is_elsewhere(n)).cloned().collect();
    }

    /// A warning for each per-host section that names a host in `hosts` over a scheme fjo does not
    /// reach it over, as one written before the host moved to https does: it applies to nothing.
    ///
    /// Only its settings that the host has none of its own for: one made since is not to be
    /// replaced by the old one.
    pub fn ignored_sections(&self, hosts: &Hosts) -> Vec<ErrorKind> {
        let sections = self.table.get("hosts").and_then(toml::Value::as_table);
        let mut warnings = Vec::new();
        for (name, settings) in sections.into_iter().flatten() {
            let (Some(host), Some(settings)) = (hosts.meant_by(name), settings.as_table()) else {
                continue;
            };
            let current = self.host_sections(host.name.as_str());
            let set_since = |key: &str| {
                current.iter().any(|(n, set)| !hosts.is_elsewhere(n) && set.contains_key(key))
            };
            let known =
                settings.iter().filter(|(key, _)| KEYS.contains(&key.as_str()) && !set_since(key));
            let commands: Vec<String> = known
                .map(|(key, value)| {
                    let set =
                        Command::new("config set").operand(key).operand(&render_scalar(value));
                    set.with_host(&host.name.to_string()).into()
                })
                .collect();
            if commands.is_empty() {
                continue;
            }
            let section = crate::http::redact::typed(name);
            let problem = format!(
                "the settings for {section} in {} are not applied: fjo reaches {} at {}",
                self.path.display(),
                host.name,
                crate::http::redact::typed(&host.url),
            );
            let fix = WarningFix::SetForHost { section, commands, path: self.path.clone() };
            warnings.push(ErrorKind::Warning { problem, fix });
        }
        warnings
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The companion `hosts.toml` path, so callers never have to re-derive it.
    pub fn hosts_path(&self) -> PathBuf {
        self.dir.join(HOSTS_FILE)
    }

    /// Writes `config.toml`: as it is on disk now, with what was changed here since it was read.
    /// What another fjo saved meanwhile stays.
    pub fn save(&mut self) -> Result<()> {
        let _lock = save::lock(&self.path, save::PATIENCE)?;
        let on_disk = Self::read(&self.path)?;
        let (table, _) = save::merged(&self.loaded, &self.table, on_disk.clone());
        // Nothing to write is nothing to be refused, for a file that is not fjo's to change.
        if table != on_disk {
            let text = toml::to_string_pretty(&table)
                .map_err(|e| local_failure("cannot serialize config", e))?;
            save::write_atomic(&self.path, &text, None)?;
        }
        self.loaded = self.table.clone();
        Ok(())
    }

    // -------------------------------------------------------------- generic get/set/list

    /// Reads a key, preferring a `[hosts."<host>"]` override over the top-level value.
    ///
    /// Returns the *stored* value, not the default — `fjo config get pager` on a fresh
    /// install should print nothing rather than inventing `less`, so that a script can tell
    /// "unset" from "explicitly set to the default".
    pub fn get(&self, host: Option<&str>, key: &str) -> Option<String> {
        self.lookup(host, key).map(render_scalar)
    }

    /// Sets a top-level key, or a per-host override in the section named `host` when it is given:
    /// a saved host's name as saved, else the host's shortest spelling, which is
    /// [`Hosts::config_key`](hosts::Hosts::config_key)'s answer for a typed `--host`.
    ///
    /// Validates against [`KEYS`] and against each key's value vocabulary, so a typo like
    /// `fjo config set prompt off` fails immediately instead of being silently ignored
    /// until someone wonders why prompting still happens.
    pub fn set(&mut self, host: Option<&HostKey>, key: &str, value: &str) -> Result<()> {
        let key = check_key(key)?;
        let value = check_value(key, value)?;
        match host {
            None => {
                self.table.insert(key.to_owned(), toml::Value::String(value));
            }
            Some(h) => {
                let hosts = self
                    .table
                    .entry("hosts".to_owned())
                    .or_insert_with(|| toml::Value::Table(toml::Table::new()));
                let Some(hosts) = hosts.as_table_mut() else {
                    return Err(usage("config.toml: `hosts` is not a table"));
                };
                let entry = hosts
                    .entry(h.as_str().to_owned())
                    .or_insert_with(|| toml::Value::Table(toml::Table::new()));
                let Some(entry) = entry.as_table_mut() else {
                    return Err(usage(format!("config.toml: `hosts.{h}` is not a table")));
                };
                entry.insert(key.to_owned(), toml::Value::String(value));
            }
        }
        Ok(())
    }

    /// Removes a key: the top-level one, or with `host` (named as for [`Config::set`]) the
    /// per-host overrides for it, from every section a read looks in, so the read finds none.
    /// Returns whether anything was there.
    pub fn unset(&mut self, host: Option<&HostKey>, key: &str) -> Result<bool> {
        let key = check_key(key)?;
        let Some(h) = host else {
            return Ok(self.table.remove(key).is_some());
        };
        let names: Vec<String> =
            self.host_sections(h.as_str()).into_iter().map(|(name, _)| name.to_owned()).collect();
        let Some(sections) = self.table.get_mut("hosts").and_then(toml::Value::as_table_mut) else {
            return Ok(false);
        };
        let mut removed = false;
        for name in names {
            if let Some(t) = sections.get_mut(&name).and_then(toml::Value::as_table_mut) {
                removed |= t.remove(key).is_some();
            }
        }
        Ok(removed)
    }

    /// Every recognized key with its **effective** value — the stored value if present,
    /// otherwise the documented default. This is what `fjo config list` prints, and the
    /// reason it shows defaults is that "what is my editor?" is the actual question.
    pub fn list(&self, host: Option<&str>) -> Vec<(&'static str, String)> {
        PrefKey::ALL.iter().map(|&k| (k.as_str(), self.effective(host, k))).collect()
    }

    /// `key`'s **effective** value: the stored value (a per-host override first), otherwise the
    /// documented default. One row of [`Config::list`].
    pub fn effective(&self, host: Option<&str>, key: PrefKey) -> String {
        self.in_effect(host, key).0
    }

    /// [`Config::effective`], and where that value is kept: `None` for the default. A stored
    /// value fjo cannot use ([`Config::unusable`]) is not in effect; the default is, as the typed
    /// getters have it.
    pub fn in_effect(&self, host: Option<&str>, key: PrefKey) -> (String, Option<Kept>) {
        let k = key.as_str();
        match self.find(host, k) {
            Some((kept, value)) if usable(k, value).is_ok() => (render_scalar(value), Some(kept)),
            _ => (default_for(k), None),
        }
    }

    /// A warning for each stored preference fjo cannot use, as only a hand edit leaves one: a
    /// value outside the key's vocabulary, or a number where a string belongs. The default is in
    /// effect in its place. Asked for after [`Config::for_hosts`], whose sections apply to
    /// nothing and are [`Config::ignored_sections`]' to report.
    pub fn unusable(&self) -> Vec<ErrorKind> {
        let sections = self.table.get("hosts").and_then(toml::Value::as_table);
        let hosts =
            sections.into_iter().flatten().filter(|(name, _)| !self.elsewhere.contains(name));
        let tables = hosts.filter_map(|(name, t)| Some((Some(name.as_str()), t.as_table()?)));
        std::iter::once((None, &self.table))
            .chain(tables)
            .flat_map(|(section, table)| {
                PrefKey::ALL.iter().filter_map(move |&key| {
                    let why = usable(key.as_str(), table.get(key.as_str())?).err()?;
                    Some(self.not_applied(section, key, &why))
                })
            })
            .collect()
    }

    fn not_applied(&self, section: Option<&str>, key: PrefKey, why: &str) -> ErrorKind {
        let shown = section.map(crate::http::redact::typed);
        let on = shown.as_deref().map(|s| format!(" for {s}")).unwrap_or_default();
        // A name `--host` does not take, or one said masked, is out of a command's reach.
        let reachable =
            section.is_none_or(|s| shown.as_deref() == Some(s) && NamedHost::parse(s).is_ok());
        ErrorKind::Warning {
            problem: format!(
                "the {key} setting{on} in {} is not applied, and the default is used: {why}",
                self.path.display()
            ),
            fix: WarningFix::SetPref {
                key,
                host: section.filter(|_| reachable).map(str::to_owned),
                edit: (!reachable).then(|| self.path.clone()),
            },
        }
    }

    /// Keys present in the file that this build does not recognise. The caller warns; we do
    /// not fail, and [`Config::save`] preserves them.
    pub fn unknown_keys(&self) -> Vec<String> {
        self.table
            .keys()
            .filter(|k| k.as_str() != "aliases" && k.as_str() != "hosts")
            .filter(|k| !KEYS.contains(&k.as_str()))
            .cloned()
            .collect()
    }

    fn lookup(&self, host: Option<&str>, key: &str) -> Option<&toml::Value> {
        self.find(host, key).map(|(_, value)| value)
    }

    fn find(&self, host: Option<&str>, key: &str) -> Option<(Kept, &toml::Value)> {
        let sections = host.map(|h| self.host_sections(h)).unwrap_or_default();
        let of_host = sections.into_iter().find_map(|(_, t)| t.get(key)).map(|v| (Kept::Host, v));
        of_host.or_else(|| self.table.get(key).map(|v| (Kept::Global, v)))
    }

    /// The per-host sections for `host` (a saved host's name as saved, or a host as typed), in
    /// the order each key is looked for in them: the section named exactly `host`, then every
    /// one whose name reads as the same host ([`HostKey::same_host`]), so a section written by
    /// hand, or by an earlier fjo, under another spelling (`bücher.example`, `0x7f.1`) still
    /// applies to each key the first does not set. A name that does not read as a host has
    /// only the section spelled exactly as it is.
    fn host_sections(&self, host: &str) -> Vec<(&str, &toml::Table)> {
        let exact = host.trim();
        let Some(sections) = self.table.get("hosts").and_then(toml::Value::as_table) else {
            return Vec::new();
        };
        let named = sections.get_key_value(exact);
        // Asked for with its scheme, the host is not a saved one, and its scheme decides. Without
        // one, the scheme is what the saved hosts say it is.
        let asked = NamedHost::parse(exact).ok().filter(|_| exact.contains("://"));
        let applies = |n: &String| match &asked {
            Some(asked) => NamedHost::parse(n).map_or(true, |named| named.agrees_with(asked)),
            None => !self.elsewhere.contains(n),
        };
        let same = sections.iter().filter(|(n, _)| {
            n.as_str() != exact && applies(n) && HostKey::saved(n).same_host(host, HostPart::Site)
        });
        named
            .into_iter()
            .chain(same)
            .filter_map(|(n, v)| v.as_table().map(|t| (n.as_str(), t)))
            .collect()
    }

    // ------------------------------------------------------------------- typed getters

    /// The configured editor, if any. The full chain, which also reads the environment and
    /// `core.editor`, is the binary's (`fjo`'s `support::interact::EditorCmd`), where a `GitCtx`
    /// is to hand.
    pub fn editor(&self, host: Option<&str>) -> Option<String> {
        self.string(host, "editor")
    }

    pub fn pager(&self, host: Option<&str>) -> Option<String> {
        self.string(host, "pager")
    }

    /// Default: [`Prompt::Enabled`]. An unrecognised stored value falls back to the default
    /// rather than erroring; [`Config::set`] already rejects bad values on the way in, so a
    /// bad value here means a hand-edited file, and refusing to run at all would be worse.
    pub fn prompt(&self, host: Option<&str>) -> Prompt {
        self.parsed(host, "prompt")
    }

    /// Whether shell completion may ask `host` for values. Default: [`ApiCompletion::Enabled`].
    pub fn api_completion(&self, host: Option<&str>) -> ApiCompletion {
        self.parsed(host, "api_completion")
    }

    pub fn browser(&self, host: Option<&str>) -> Option<String> {
        self.string(host, "browser")
    }

    /// Browser to launch: config → `$BROWSER` → the platform's default handler (signalled by
    /// `None`, which the caller passes to the `open` crate).
    pub fn resolved_browser(&self, host: Option<&str>, env: &dyn Env) -> Option<String> {
        self.browser(host).or_else(|| env.get("BROWSER"))
    }

    /// Default: [`CredentialStore::Keyring`]. Note this is only the *preference*; the actual
    /// store is chosen by [`secrets::Credentials`], which also honours
    /// `FJO_CREDENTIAL_STORE`, `--insecure-storage`, and the cached per-host probe result.
    pub fn credential_store(&self, host: Option<&str>) -> CredentialStore {
        self.parsed(host, "credential_store")
    }

    /// The OAuth2 client id to log in with, when this instance registers its own application.
    ///
    /// Unset means [`crate::oauth::BUILTIN_CLIENT_ID`], which every stock Forgejo accepts. The
    /// per-host form is the one that matters: a user with one instance whose administrator
    /// disabled the built-in applications should not have to pass `--client-id` to every other
    /// instance as well.
    pub fn oauth_client_id(&self, host: Option<&str>) -> Option<String> {
        self.string(host, "oauth_client_id")
    }

    /// Default: [`ColorPref::Auto`].
    pub fn color(&self, host: Option<&str>) -> ColorPref {
        self.parsed(host, "color")
    }

    /// Whether remotes fjo creates use HTTPS or SSH. Default: [`GitProtocol::Https`]. A per-host
    /// override beats the global value, as for every preference.
    pub fn git_protocol(&self, host: Option<&str>) -> GitProtocol {
        self.parsed(host, "git_protocol")
    }

    /// How long a connection to the host may stall before a request fails. Default: no limit.
    /// An unparsable stored value is no limit too, like the other typed getters.
    pub fn http_timeout(&self, host: Option<&str>) -> HttpTimeout {
        self.string(host, "http_timeout").and_then(|s| s.parse().ok()).unwrap_or_default()
    }

    fn string(&self, host: Option<&str>, key: &str) -> Option<String> {
        self.lookup(host, key)?.as_str().map(str::to_owned).filter(|s| !s.is_empty())
    }

    fn parsed<T: std::str::FromStr + Default>(&self, host: Option<&str>, key: &str) -> T {
        self.string(host, key).and_then(|s| s.parse().ok()).unwrap_or_default()
    }

    // ------------------------------------------------------------------------ aliases

    /// User-defined command aliases, e.g. `co = "pr checkout"`.
    pub fn aliases(&self) -> BTreeMap<String, String> {
        self.table
            .get("aliases")
            .and_then(toml::Value::as_table)
            .map(|t| {
                t.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn alias(&self, name: &str) -> Option<String> {
        self.table.get("aliases")?.as_table()?.get(name)?.as_str().map(str::to_owned)
    }

    /// Rejects an alias that shadows nothing in particular — validation of the *expansion*
    /// belongs to the binary, which is the only place that knows the command tree.
    pub fn set_alias(&mut self, name: &str, expansion: &str) -> Result<()> {
        if name.trim().is_empty() || name.starts_with('-') {
            return Err(usage(format!("{name:?} is not a usable alias name")));
        }
        let t = self
            .table
            .entry("aliases".to_owned())
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        let Some(t) = t.as_table_mut() else {
            return Err(usage("config.toml: `aliases` is not a table"));
        };
        t.insert(name.to_owned(), toml::Value::String(expansion.to_owned()));
        Ok(())
    }

    /// Removes every alias in `names`, returning how many there were. Names that are not
    /// aliases are skipped; a caller that must refuse them checks [`Config::alias`] first.
    pub fn remove_aliases<'a>(&mut self, names: impl IntoIterator<Item = &'a str>) -> usize {
        let Some(table) = self.table.get_mut("aliases").and_then(toml::Value::as_table_mut) else {
            return 0;
        };
        names.into_iter().filter(|name| table.remove(*name).is_some()).count()
    }
}

/// The part of `config.toml` a preference in effect is kept in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kept {
    /// The host's own section.
    Host,
    /// The top level.
    Global,
}

/// Whether the typed getters read `value` as `key`'s, or why not.
fn usable(key: &'static str, value: &toml::Value) -> std::result::Result<(), String> {
    let Some(text) = value.as_str() else {
        return Err(format!("{value} is not a quoted string"));
    };
    match check_value(key, text) {
        Ok(_) => Ok(()),
        Err(e) => Err(crate::error::render::headline(e.kind())),
    }
}

fn check_key(key: &str) -> Result<&'static str> {
    match key.parse::<Key>()? {
        Key::Pref(k) => Ok(k.as_str()),
        Key::Instance(k) => Err(usage(format!(
            "{k} is an instance setting, stored in hosts.toml; name the instance with --host"
        ))),
    }
}

fn check_value(key: &'static str, value: &str) -> Result<String> {
    let bad = |allowed: &[&str]| {
        usage(format!(
            "{value:?} is not a valid value for {key}; expected one of: {}",
            allowed.join(", ")
        ))
    };
    match key {
        "prompt" => {
            value.parse::<Prompt>().map(|v| v.as_str().to_owned()).map_err(|()| bad(Prompt::VALUES))
        }
        "api_completion" => value
            .parse::<ApiCompletion>()
            .map(|v| v.as_str().to_owned())
            .map_err(|()| bad(ApiCompletion::VALUES)),
        "color" => value
            .parse::<ColorPref>()
            .map(|v| v.as_str().to_owned())
            .map_err(|()| bad(ColorPref::VALUES)),
        "credential_store" => value
            .parse::<CredentialStore>()
            .map(|v| v.as_str().to_owned())
            .map_err(|()| bad(CredentialStore::VALUES)),
        "git_protocol" => value
            .parse::<GitProtocol>()
            .map(|v| v.as_str().to_owned())
            .map_err(|()| bad(GitProtocol::VALUES)),
        "http_timeout" => value.parse::<HttpTimeout>().map(|_| value.trim().to_owned()),
        _ => Ok(value.to_owned()),
    }
}

/// The documented default for each key, as `list` should display it. An empty string means
/// "unset, and the fallback is described by the corresponding `resolved_*` method".
fn default_for(key: &str) -> String {
    match key {
        "prompt" => Prompt::default().as_str().to_owned(),
        "api_completion" => ApiCompletion::default().as_str().to_owned(),
        "color" => ColorPref::default().as_str().to_owned(),
        "credential_store" => CredentialStore::default().as_str().to_owned(),
        "git_protocol" => GitProtocol::default().as_str().to_owned(),
        "http_timeout" => HttpTimeout::NONE.to_string(),
        _ => String::new(),
    }
}

/// Renders a TOML scalar the way `config get` should print it. Non-scalars (a table where a
/// string belongs) print as their TOML form rather than erroring, because `config get` is a
/// diagnostic tool and hiding the mess would make it useless.
fn render_scalar(v: &toml::Value) -> String {
    match v {
        toml::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorKind;

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    /// Bug this prevents: a broken `config.toml` or `hosts.toml` reported with the parser's
    /// excerpt of the broken line, so a token on that line (an unquoted one, a value of the
    /// wrong type) was printed. The file, line, column and message are said, the message masked.
    #[test]
    fn a_broken_file_is_reported_without_its_line() {
        let dir = tmp();
        for (text, line, column) in [
            ("[hosts.\"h\"]\ntoken = S3cr3tT0kenBBB\n", 2, 9),
            ("[hosts.\"h\"]\nprompt = \"S3cr3tT0kenAAA\n", 2, 25),
        ] {
            std::fs::write(dir.path().join(CONFIG_FILE), text).unwrap();
            let e = Config::load_from_dir(dir.path()).expect_err(text).to_string();
            assert!(!e.contains("S3cr3tT0ken"), "{e}");
            let path = dir.path().join(CONFIG_FILE);
            let want =
                format!("{} is not valid TOML: line {line}, column {column}: ", path.display());
            assert!(e.starts_with(&want), "{e}");
        }
        for (text, line, column) in [
            ("[[hosts]]\nname = \"h\"\nlogins = \"S3cr3tT0kenCCC\"\n", 3, 10),
            ("[[hosts]]\nname = \"h\"\ntoken = S3cr3tT0kenBBB\n", 3, 9),
        ] {
            let path = dir.path().join(HOSTS_FILE);
            std::fs::write(&path, text).unwrap();
            let e = Hosts::load_at(&path).map(|_| ()).expect_err(text).to_string();
            assert!(!e.contains("S3cr3tT0ken"), "{e}");
            let want =
                format!("{} is not valid TOML: line {line}, column {column}: ", path.display());
            assert!(e.starts_with(&want), "{e}");
        }
    }

    /// Bug this prevents: a value of the wrong type shorter than eight characters echoed in the
    /// parser's message (`invalid type: string "abc1234"`), because masking skipped anything
    /// that short. The spanned value is never printed, whatever its length.
    #[test]
    fn a_short_value_in_a_broken_file_is_not_echoed() {
        let dir = tmp();
        let path = dir.path().join(HOSTS_FILE);
        for (value, text) in [
            ("abc1234", "[[hosts]]\nname = \"h\"\nlogins = \"abc1234\"\n"),
            ("q9", "[[hosts]]\nname = \"h\"\nlogins = 'q9'\n"),
            ("7", "[[hosts]]\nname = \"h\"\nlogins = 7\n"),
        ] {
            std::fs::write(&path, text).unwrap();
            let e = Hosts::load_at(&path).map(|_| ()).expect_err(text).to_string();
            let message = e.split_once(": line 3, column 10: ").map(|(_, m)| m).expect(&e);
            assert!(!message.contains(value), "{value}: {e}");
            assert!(!message.is_empty(), "{e}");
        }
    }

    /// Bug this prevents: a value the parser decoded before quoting it in its message, so the
    /// raw text in the file matched nothing there: `'p\ss0rd'` came back as `"p\\ss0rd"`, and
    /// `"\u0053\u0033cr3t"` as `"S3cr3t"`. Once a value is spanned, nothing of the parser's
    /// message is printed — only where, and what kind of problem, in fjo's own words.
    #[test]
    fn an_escaped_value_in_a_broken_file_is_not_echoed() {
        let dir = tmp();
        let path = dir.path().join(HOSTS_FILE);
        for (text, decoded) in [
            ("[[hosts]]\nname = \"h\"\nlogins = 'p\\ss0rd'\n", "ss0rd"),
            ("[[hosts]]\nname = \"h\"\nlogins = \"p\\\\ss0rd\"\n", "ss0rd"),
            ("[[hosts]]\nname = \"h\"\nlogins = \"\\u0053\\u0033cr3t\"\n", "cr3t"),
            ("[[hosts]]\nname = \"h\"\nlogins = \"\\u0041\"\n", "A"),
            ("[[hosts]]\nname = \"h\"\nlogins = 'q9'\n", "q9"),
        ] {
            std::fs::write(&path, text).unwrap();
            let e = Hosts::load_at(&path).map(|_| ()).expect_err(text).to_string();
            let message = e.split_once(": line 3, column 10: ").map(|(_, m)| m).expect(&e);
            assert!(!message.contains(decoded), "{text:?}: {e}");
            assert_eq!(message, "a value of the wrong type", "{text:?}: {e}");
        }
    }

    /// Bug this prevents: every kind of error outside a short list said as "invalid value", so
    /// a missing `name`, an unclosed table or a missing `=` read like a bad value somewhere.
    /// A key is named, since keys are not secret; a syntax error is the parser's own fixed
    /// sentence; a value never is.
    #[test]
    fn a_broken_file_says_which_key_or_what_syntax() {
        let dir = tmp();
        let path = dir.path().join(HOSTS_FILE);
        for (text, said, secret) in [
            ("[[hosts]]\nurl = \"https://h\"\n", "a key that must be set is missing: `name`", ""),
            (
                "[[hosts]]\nname = \"h\"\nlogins = [1,,2]\n",
                "extra comma in array, expected value",
                "",
            ),
            (
                "[[hosts]]\nname = \"h\"\ntoken = S3cr3tT0ken\n",
                "string values must be quoted",
                "S3cr3t",
            ),
            ("[[hosts]]\nname = \"h\"\nport = 12sekrit\n", "invalid float", "sekrit"),
            ("[hosts\nname = \"h\"\n", "unclosed table, expected `]`", ""),
            ("[[hosts]]\nname \"h\"\n", "key with no value, expected `=`", ""),
        ] {
            std::fs::write(&path, text).unwrap();
            let e = Hosts::load_at(&path).map(|_| ()).expect_err(text).to_string();
            assert!(e.contains(said), "{text:?}: {e}");
            assert!(secret.is_empty() || !e.contains(secret), "{text:?}: {e}");
        }
        for (message, said) in [
            ("unknown field `bogus`, expected `name` or `url`", "a key fjo does not know: `bogus`"),
            ("duplicate field `url`", "a key given twice: `url`"),
            (
                "unknown variant `S3cr3t`, expected `a` or `b`",
                "a value that is not one of the accepted ones",
            ),
            ("invalid value: string \"S3cr3t\", expected a host", "invalid value"),
            ("something fjo has never seen: S3cr3t", "invalid value"),
        ] {
            assert_eq!(unechoed(message), said, "{message}");
        }
    }

    /// Bug this prevents: a quoted key that holds an escape sequence (`"\u001b[31m" = 1`)
    /// printed in backticks as it is, so the terminal ran it. A key is shown only when it is a
    /// bare key, which has nothing a terminal acts on.
    #[test]
    fn a_key_that_needs_quoting_is_not_shown() {
        for message in [
            "unknown field `\x1b[31m`, expected `name` or `url`",
            "unknown field `a b`, expected `name`",
            "duplicate field `\u{9b}2J`",
            "missing field ``",
        ] {
            let said = unechoed(message);
            assert!(!said.contains('`') && !said.chars().any(char::is_control), "{said:?}");
        }
        assert_eq!(unechoed("unknown field `Bo_gus-2`"), "a key fjo does not know: `Bo_gus-2`");
    }

    #[test]
    fn missing_file_is_defaults_not_an_error() {
        // Regression net for: a fresh install where `fjo --version` fails because there
        // is no config.toml yet.
        let dir = tmp();
        let c = Config::load_from_dir(dir.path()).unwrap();
        assert_eq!(c.prompt(None), Prompt::Enabled);
        assert_eq!(c.color(None), ColorPref::Auto);
        assert_eq!(c.credential_store(None), CredentialStore::Keyring);
        assert_eq!(c.editor(None), None);
    }

    #[test]
    fn round_trip_through_disk() {
        let dir = tmp();
        let mut c = Config::empty_at(dir.path());
        c.set(None, "editor", "hx").unwrap();
        c.set(None, "prompt", "disabled").unwrap();
        c.set(Some(&HostKey::parse("git.example.org").unwrap()), "pager", "cat").unwrap();
        c.set_alias("co", "pr checkout").unwrap();
        c.save().unwrap();

        let reread = Config::load_from_dir(dir.path()).unwrap();
        assert_eq!(reread.editor(None).as_deref(), Some("hx"));
        assert_eq!(reread.prompt(None), Prompt::Disabled);
        assert_eq!(reread.alias("co").as_deref(), Some("pr checkout"));
        // Per-host override wins over the (absent) global value...
        assert_eq!(reread.pager(Some("git.example.org")).as_deref(), Some("cat"));
        // ...and does not leak to other hosts.
        assert_eq!(reread.pager(Some("codeberg.org")), None);
    }

    #[test]
    fn per_host_override_beats_global() {
        let dir = tmp();
        let mut c = Config::empty_at(dir.path());
        c.set(None, "editor", "vim").unwrap();
        c.set(Some(&HostKey::parse("git.example.org").unwrap()), "editor", "hx").unwrap();
        assert_eq!(c.editor(None).as_deref(), Some("vim"));
        assert_eq!(c.editor(Some("git.example.org")).as_deref(), Some("hx"));
        assert_eq!(c.editor(Some("codeberg.org")).as_deref(), Some("vim"));
    }

    /// Bug this prevents: a per-host section saved under a host's earlier spelling no longer
    /// applying once the parser spells internationalised names and IP addresses as it now does.
    #[test]
    fn a_per_host_section_under_an_earlier_spelling_still_applies() {
        let dir = tmp();
        std::fs::write(
            dir.path().join("config.toml"),
            "editor = \"vim\"\n[hosts.\"bücher.example\"]\neditor = \"hx\"\n\
             [hosts.\"0x7f.1\"]\neditor = \"nano\"\n[hosts.\"127.0.0.1\"]\neditor = \"ed\"\n\
             [hosts.\"not a host\"]\neditor = \"joe\"\n",
        )
        .unwrap();
        let c = Config::load_from_dir(dir.path()).unwrap();
        assert_eq!(c.editor(Some("bücher.example")).as_deref(), Some("hx"));
        assert_eq!(c.editor(Some("xn--bcher-kva.example")).as_deref(), Some("hx"));
        // The section under exactly the name asked for wins: a saved host's, as it is saved.
        assert_eq!(c.editor(Some("0x7f.1")).as_deref(), Some("nano"));
        assert_eq!(c.editor(Some("127.0.0.1")).as_deref(), Some("ed"));
        assert_eq!(c.editor(Some("http://127.0.0.1/")).as_deref(), Some("nano"));
        // A saved name that no longer reads as a host still has its own section.
        assert_eq!(c.editor(Some("not a host")).as_deref(), Some("joe"));
        assert_eq!(c.editor(Some("not  a host")).as_deref(), Some("vim"));
    }

    /// Bug this prevents: a section written with a scheme read as its bare host, so the settings
    /// for an address over http applied to the instance fjo reaches over https at that name.
    #[test]
    fn a_section_with_a_scheme_is_for_the_instance_on_that_scheme() {
        let dir = tmp();
        std::fs::write(
            dir.path().join("config.toml"),
            "editor = \"vim\"\n[hosts.\"https://a.example\"]\neditor = \"hx\"\n\
             [hosts.\"http://b.example\"]\neditor = \"nano\"\n\
             [hosts.\"http://c.example\"]\neditor = \"ed\"\n\
             [hosts.\"http://d.example\"]\neditor = \"joe\"\n\
             [hosts.\"d.example\"]\npager = \"cat\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("hosts.toml"),
            "version = 1\n\
             [[hosts]]\nname = \"a.example\"\nurl = \"https://a.example\"\n\
             [[hosts]]\nname = \"b.example\"\nurl = \"http://b.example\"\n\
             [[hosts]]\nname = \"c.example\"\nurl = \"https://c.example\"\n\
             [[hosts]]\nname = \"d.example\"\nurl = \"https://d.example\"\n",
        )
        .unwrap();
        let mut c = Config::load_from_dir(dir.path()).unwrap();
        c.for_hosts(&Hosts::load_from_dir(dir.path()).unwrap());
        assert_eq!(c.editor(Some("a.example")).as_deref(), Some("hx"));
        assert_eq!(c.editor(Some("b.example")).as_deref(), Some("nano"));
        assert_eq!(c.editor(Some("c.example")).as_deref(), Some("vim"));
        // Nor does it hide the one written under the host's own name, and it is kept in the file.
        assert_eq!(c.editor(Some("d.example")).as_deref(), Some("vim"));
        assert_eq!(c.pager(Some("d.example")).as_deref(), Some("cat"));
        c.set(Some(&HostKey::parse("c.example").unwrap()), "editor", "hx").unwrap();
        c.save().unwrap();
        let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(text.contains("[hosts.\"http://c.example\"]\neditor = \"ed\""), "{text}");
        assert!(text.contains("[hosts.\"c.example\"]\neditor = \"hx\""), "{text}");
    }

    /// Bug this prevents: a key read from the first section that names the host, and from none
    /// after it, so a hand-written section under another spelling stopped applying as soon as a
    /// section under the host's own name held any other key. Each key is looked for in every
    /// section that names the host, the one under its own name first.
    #[test]
    fn each_key_is_looked_for_in_every_section_for_the_host() {
        let dir = tmp();
        std::fs::write(
            dir.path().join("config.toml"),
            "[hosts.\"127.0.0.1\"]\neditor = \"ed\"\n[hosts.\"0x7f.1\"]\npager = \"cat\"\n\
             editor = \"nano\"\n",
        )
        .unwrap();
        let c = Config::load_from_dir(dir.path()).unwrap();
        assert_eq!(c.pager(Some("127.0.0.1")).as_deref(), Some("cat"));
        assert_eq!(c.editor(Some("127.0.0.1")).as_deref(), Some("ed"));
        assert_eq!(c.editor(Some("0x7f.1")).as_deref(), Some("nano"));
    }

    #[test]
    fn unknown_keys_survive_a_write() {
        // Regression net for: an older fjo deleting a newer fjo's settings on `config set`.
        let dir = tmp();
        std::fs::write(dir.path().join(CONFIG_FILE), "editor = \"hx\"\nfuture_thing = 7\n")
            .unwrap();
        let mut c = Config::load_from_dir(dir.path()).unwrap();
        assert_eq!(c.unknown_keys(), vec!["future_thing".to_owned()]);
        c.set(None, "pager", "less").unwrap();
        c.save().unwrap();
        let text = std::fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap();
        assert!(text.contains("future_thing"), "unknown key was dropped: {text}");
    }

    #[test]
    fn set_rejects_bad_keys_and_values() {
        let dir = tmp();
        let mut c = Config::empty_at(dir.path());
        let e = c.set(None, "promt", "enabled").unwrap_err();
        assert!(matches!(*e.kind, ErrorKind::Usage(_)));
        // "off" is the obvious guess and is wrong; failing loudly beats being ignored.
        let e = c.set(None, "prompt", "off").unwrap_err();
        match &*e.kind {
            ErrorKind::Usage(m) => assert!(m.contains("enabled"), "{m}"),
            other => panic!("wrong kind: {other:?}"),
        }
    }

    #[test]
    fn malformed_file_is_an_error() {
        let dir = tmp();
        std::fs::write(dir.path().join(CONFIG_FILE), "editor = ").unwrap();
        assert!(Config::load_from_dir(dir.path()).is_err());
    }

    #[test]
    fn config_dir_precedence() {
        let e = MapEnv::new().with("FJO_CONFIG_DIR", "/a").with("XDG_CONFIG_HOME", "/b");
        assert_eq!(config_dir(&e).unwrap(), PathBuf::from("/a"));
        let e = MapEnv::new().with("XDG_CONFIG_HOME", "/b");
        assert_eq!(config_dir(&e).unwrap(), PathBuf::from("/b/fjo"));
    }

    /// Bug this prevents: a value that is not UTF-8 read lossily, so a token or host came out
    /// with U+FFFD in it, and a configuration directory with such bytes in its name was replaced
    /// by a different, lossy path. A string lookup counts it as unset; a path lookup keeps it.
    #[cfg(unix)]
    #[test]
    fn a_value_that_is_not_utf8_is_unset_as_text_and_kept_as_a_path() {
        use std::os::unix::ffi::OsStringExt;
        let raw = std::ffi::OsString::from_vec(b"/tmp/caf\xe9".to_vec());
        let e =
            MapEnv::new().with_os("FJO_CONFIG_DIR", raw.clone()).with_os("FJO_TOKEN", raw.clone());
        assert_eq!(e.presence("FJO_TOKEN"), Presence::NotUnicode(raw.clone()));
        assert_eq!(e.get("FJO_TOKEN"), None, "not a lossy token");
        assert_eq!(config_dir(&e).unwrap(), PathBuf::from(raw), "the path, byte for byte");
        assert_eq!(MapEnv::new().with("X", "").get_os("X"), None, "empty is still unset");
    }

    #[test]
    fn keys_are_the_preference_names() {
        let names: Vec<&str> = PrefKey::ALL.iter().map(|k| k.as_str()).collect();
        assert_eq!(names, KEYS);
    }

    #[test]
    fn unknown_key_lists_preferences_and_instance_settings_separately() {
        let e = "credentials_store".parse::<Key>().unwrap_err();
        let msg = e.to_string();
        let prefs = msg.find("preferences:").unwrap();
        let inst = msg.find("instance settings").unwrap();
        assert!(prefs < msg.find("credential_store").unwrap());
        assert!(inst < msg.find("ca_file").unwrap(), "{msg}");
        assert_eq!("ca_file".parse::<Key>().unwrap(), Key::Instance(InstanceKey::CaFile));
        // `Config::set` says where an instance key belongs instead of calling it unknown.
        let dir = tmp();
        let e = Config::empty_at(dir.path()).set(None, "ca_file", "/x").unwrap_err();
        assert!(e.to_string().contains("--host"), "{e}");
    }

    #[test]
    fn http_timeout_rejects_a_bare_number() {
        let dir = tmp();
        let mut c = Config::empty_at(dir.path());
        assert_eq!(c.set(None, "http_timeout", "30").unwrap_err().exit_code(), 2);
        let host = HostKey::parse("git.example.org").unwrap();
        c.set(Some(&host), "http_timeout", "30s").unwrap();
        assert_eq!(
            c.http_timeout(Some("git.example.org")).get(),
            Some(std::time::Duration::from_secs(30))
        );
        assert_eq!(c.http_timeout(None), HttpTimeout::NONE);
        let listed: BTreeMap<_, _> = c.list(None).into_iter().collect();
        // The default lists as what `config set http_timeout` takes back.
        assert_eq!(listed["http_timeout"], "0");
        assert_eq!(listed["http_timeout"].parse::<HttpTimeout>().unwrap(), HttpTimeout::NONE);
    }

    #[test]
    fn git_protocol_defaults_to_https_and_a_host_override_wins() {
        let dir = tmp();
        let mut c = Config::empty_at(dir.path());
        assert_eq!(c.git_protocol(None), GitProtocol::Https);
        assert_eq!(c.set(None, "git_protocol", "git").unwrap_err().exit_code(), 2);
        c.set(None, "git_protocol", "SSH").unwrap();
        c.set(Some(&HostKey::parse("git.example.org").unwrap()), "git_protocol", "https").unwrap();
        assert_eq!(c.git_protocol(None), GitProtocol::Ssh);
        assert_eq!(c.git_protocol(Some("codeberg.org")), GitProtocol::Ssh);
        assert_eq!(c.git_protocol(Some("git.example.org")), GitProtocol::Https);
        assert_eq!(c.get(None, "git_protocol").as_deref(), Some("ssh"), "stored normalised");
    }

    #[test]
    fn remove_aliases_counts_what_was_there() {
        let dir = tmp();
        let mut c = Config::empty_at(dir.path());
        assert_eq!(c.remove_aliases(["a"]), 0, "no aliases table at all");
        c.set_alias("a", "pr list").unwrap();
        c.set_alias("b", "issue list").unwrap();
        c.set_alias("c", "repo view").unwrap();
        assert_eq!(c.remove_aliases(["a", "nope", "c"]), 2);
        assert_eq!(c.aliases().into_keys().collect::<Vec<_>>(), ["b"]);
    }

    #[test]
    fn list_shows_effective_values() {
        let dir = tmp();
        let mut c = Config::empty_at(dir.path());
        c.set(None, "color", "never").unwrap();
        let listed: BTreeMap<_, _> = c.list(None).into_iter().collect();
        assert_eq!(listed["color"], "never");
        assert_eq!(listed["prompt"], "enabled");
        assert_eq!(listed["editor"], "");
    }
}
