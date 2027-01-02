//! `ChildCommand` — a `std::process::Command` whose arguments are encoded for
//! the kind of child the program is.
//!
//! On Windows a child re-parses its own command line. An MSYS/Cygwin child
//! (Git for Windows' `grep`, `find`, `ls`, …) does it with Cygwin's
//! `build_argv` and `globify`, which strip quotes, expand globs and read
//! response files, so an argument meant literally is quoted for those rules
//! (#3727, #5579). A program recognised as MSYS/Cygwin by the runtime DLL it
//! loads gets the exact bytes for those rules; any other gets bytes a native
//! child reads exactly too. A program cmd.exe parses — `cmd` itself and every `.bat`/`.cmd`
//! shim — decodes none of that quoting and is left on std's encoders instead,
//! and on Windows cmd's `/S /C` script is written verbatim to its command line.
//! On Unix the argument vector reaches the child as it is, so none of this
//! applies there.
//!
//! The type holds its `Command` privately, with no `Deref` and no accessor, so
//! std's unencoded `arg` is out of reach: an extension trait could not replace
//! it, since an inherent method always wins over a trait method of the same name.

use std::ffi::OsStr;
use std::process::{Child, Command, ExitStatus, Output, Stdio};

/// Characters Cygwin's `build_argv` and `globify` reinterpret when the parent is
/// not a Cygwin process (`winsup/cygwin/dcrt0.cc`): both quote characters, and
/// `globify`'s own trigger set. A leading `~` is expanded via `GLOB_TILDE`.
///
/// std only ever quotes on a space or a tab, so every one of these reaches an
/// MSYS child reinterpreted unless we wrap the argument ourselves.
#[cfg(any(windows, test))]
const CYGWIN_REINTERPRETED: &[char] = &['"', '\'', '(', ')', '*', '?', '[', '{', '}'];

#[cfg(any(windows, test))]
const QUOTE: u16 = b'"' as u16;
#[cfg(any(windows, test))]
const BACKSLASH: u16 = b'\\' as u16;

/// The longest command line Windows' `CreateProcessW` accepts, in UTF-16 units, its
/// terminating NUL included. Past it the spawn fails with `os error 206`.
#[cfg(any(windows, test))]
pub const COMMAND_LINE_LIMIT: usize = 32_767;

/// Arguments are handled as UTF-16 code units, what a Windows command line is
/// made of, so an unpaired surrogate is encoded like any other text (#4116).
/// Every character the rules test for is ASCII.
#[cfg(any(windows, test))]
fn has_any(units: &[u16], set: &[char]) -> bool {
    units.iter().any(|&u| set.iter().any(|&c| u == c as u16))
}

/// `text` as the UTF-16 units of a Windows command line. Off Windows, where only
/// the tests read it, a lossy conversion is all the length needs.
#[cfg(any(windows, test))]
fn utf16_of(text: &OsStr) -> Vec<u16> {
    #[cfg(windows)]
    {
        std::os::windows::ffi::OsStrExt::encode_wide(text).collect()
    }
    #[cfg(not(windows))]
    {
        text.to_string_lossy().encode_utf16().collect()
    }
}

#[cfg(any(windows, test))]
fn starts_with(units: &[u16], c: char) -> bool {
    units.first() == Some(&(c as u16))
}

/// `globify`'s `is_dos_path` for a UNC path: `\\`, a letter, and a later `\`.
#[cfg(any(windows, test))]
fn is_unc_path(units: &[u16]) -> bool {
    matches!(units, [BACKSLASH, BACKSLASH, host, rest @ ..]
        if u8::try_from(*host).is_ok_and(|h| h.is_ascii_alphabetic()) && rest.contains(&BACKSLASH))
}

#[cfg(any(windows, test))]
fn needs_quoting(units: &[u16]) -> bool {
    // `build_argv` ends an argument at `\n` or `\r` as well as at a space, and
    // replaces an unquoted word that starts with `@` by the contents of the
    // file it names.
    starts_with(units, '@')
        || has_any(units, &['\n', '\r'])
        || starts_with(units, '~')
        || has_any(units, CYGWIN_REINTERPRETED)
}

/// Encode one argument for a child's raw command line the way libuv's
/// `quote_cmd_arg` does: wrap it in `"`, escape an inner `"` as `\"`, and double
/// every backslash run that ends up in front of a quote so it stays literal.
///
/// std's encoder emits the same bytes but wraps only for a space or a tab, which
/// is what leaves MSYS children with a mangled command line (#3727).
///
/// These bytes are exact for a native child, which parses by the MSVCRT rules.
/// An MSYS/Cygwin child differs: inside the quotes `globify` collapses every
/// `\\` to `\`, not only a run in front of a quote. A child recognised as one
/// ([`argv_parser`]) gets [`quote_arg_for_msys_child`] instead; one that is not,
/// such as a Scoop or Chocolatey shim, still loses a backslash of each pair
/// (#4326).
#[cfg(any(windows, test))]
fn quote_arg_for_child(units: &[u16]) -> Vec<u16> {
    let mut out = Vec::with_capacity(units.len() + 2);
    out.push(QUOTE);
    let mut backslashes = 0usize;
    for &unit in units {
        match unit {
            BACKSLASH => backslashes += 1,
            QUOTE => {
                out.extend(std::iter::repeat_n(BACKSLASH, backslashes * 2 + 1));
                backslashes = 0;
                out.push(QUOTE);
            }
            _ => {
                out.extend(std::iter::repeat_n(BACKSLASH, backslashes));
                backslashes = 0;
                out.push(unit);
            }
        }
    }
    // The closing quote is a quote too, so a trailing run is doubled as well.
    out.extend(std::iter::repeat_n(BACKSLASH, backslashes * 2));
    out.push(QUOTE);
    out
}

/// Encode one argument for an MSYS/Cygwin child that globs its command line:
/// wrapped in `"`, every `\` written `\\` and every `"` written `\"`, which is
/// what `quoted` and `globify` undo (#5579).
#[cfg(any(windows, test))]
fn quote_arg_for_msys_child(units: &[u16]) -> Vec<u16> {
    let mut out = Vec::with_capacity(units.len() + 2);
    out.push(QUOTE);
    for &unit in units {
        if unit == QUOTE || unit == BACKSLASH {
            out.push(BACKSLASH);
        }
        out.push(unit);
    }
    out.push(QUOTE);
    out
}

/// How a program reads its command line, where cmd.exe does not.
#[cfg(any(windows, test))]
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum ArgvParser {
    /// By the MSVCRT rules, or unknown.
    Native,
    /// By the MSYS/Cygwin runtime. Globbing is its default; with `noglob` set,
    /// `quoted` only drops the quote pair, so nothing inside it may be escaped.
    Msys { glob: bool },
}

/// The environment variable configuring the runtime `program` loads, or `None`
/// for a program that loads neither. Both installers keep the DLL beside their
/// programs; Git for Windows' `bin\sh.exe` and `bin\bash.exe` are launchers for
/// the ones in `usr\bin`. A bare name has no directory to look in.
#[cfg(any(windows, test))]
fn msys_options_var(program: &std::path::Path) -> Option<&'static str> {
    let dir = program.parent().filter(|d| !d.as_os_str().is_empty())?;
    if dir.join("msys-2.0.dll").is_file() {
        return Some("MSYS");
    }
    if dir.join("cygwin1.dll").is_file() {
        return Some("CYGWIN");
    }
    let launcher = program
        .file_stem()
        .is_some_and(|s| s.eq_ignore_ascii_case("sh") || s.eq_ignore_ascii_case("bash"));
    (launcher && dir.parent()?.join("usr/bin/msys-2.0.dll").is_file()).then_some("MSYS")
}

/// Whether the `MSYS`/`CYGWIN` options leave globbing on, read as the runtime's
/// `parse_options` and `glob_init` do: the last `glob` setting wins, and `no`,
/// `-` or an empty value turns it off.
#[cfg(any(windows, test))]
fn globbing_enabled(options: &str) -> bool {
    let mut enabled = true;
    for token in options.split([' ', '\t']) {
        let token = token.to_ascii_lowercase();
        let negated = token.strip_prefix("no").or_else(|| token.strip_prefix('-'));
        let setting = negated.unwrap_or(&token);
        let (name, value) = setting
            .split_once('=')
            .or_else(|| setting.split_once(':'))
            .map_or((setting, None), |(name, value)| (name, Some(value)));
        if name == "glob" {
            enabled = negated.is_none() && value != Some("");
        }
    }
    enabled
}

#[cfg(any(windows, test))]
fn argv_parser(program: &OsStr, env: impl Fn(&str) -> Option<std::ffi::OsString>) -> ArgvParser {
    match msys_options_var(program.as_ref()) {
        None => ArgvParser::Native,
        Some(var) => ArgvParser::Msys {
            glob: env(var).is_none_or(|v| globbing_enabled(&v.to_string_lossy())),
        },
    }
}

/// How many UTF-16 units std's own encoder (`append_arg`, with no forced quotes) writes for
/// `units`: wrapped in `"` only for a space, a tab or an empty argument, each `"` escaped with
/// one more backslash than the run in front of it, and a trailing run doubled when wrapped.
#[cfg(any(windows, test))]
fn std_encoded_len(units: &[u16]) -> usize {
    let quoted = units.is_empty() || has_any(units, &[' ', '\t']);
    let mut len = units.len();
    let mut backslashes = 0usize;
    for &unit in units {
        match unit {
            BACKSLASH => backslashes += 1,
            QUOTE => {
                len += backslashes + 1;
                backslashes = 0;
            }
            _ => backslashes = 0,
        }
    }
    if quoted {
        len += 2 + backslashes;
    }
    len
}

/// How one argument is written to the child's command line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sent {
    /// [`ChildCommand::arg`]: quoted so the child takes it literally.
    Literal,
    /// [`ChildCommand::glob_arg`]: std's encoding, which leaves a glob for an MSYS child.
    ChildGlobs,
    /// `verbatim_arg`: written as it is.
    #[cfg_attr(not(windows), allow(dead_code))]
    Verbatim,
}

/// A shell family, told apart by the program's name.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum ShellKind {
    Cmd,
    PowerShell,
    Posix,
}

/// The shell family `shell` names, bare, with an extension or as a path.
///
/// Both separators are honoured on every platform, so a Windows path is
/// classified the same way wherever the decision is tested.
pub(crate) fn shell_kind(shell: &str) -> ShellKind {
    let basename = shell
        .rsplit_once(['/', '\\'])
        .map_or(shell, |(_, name)| name);
    let named = |names: &[&str]| names.iter().any(|n| basename.eq_ignore_ascii_case(n));

    if named(&["cmd", "cmd.exe"]) {
        ShellKind::Cmd
    } else if named(&["powershell", "powershell.exe", "pwsh", "pwsh.exe"]) {
        ShellKind::PowerShell
    } else {
        ShellKind::Posix
    }
}

/// True for a program whose command line cmd.exe parses: `cmd` itself, bare,
/// with its extension or as a path, and every `.bat`/`.cmd` shim. The literal
/// quoting is written for Cygwin's rules, which cmd does not decode, so these
/// are left to std: its batch-aware encoder for a shim, its general-purpose
/// one for `cmd` itself.
fn parses_like_cmd(program: &OsStr) -> bool {
    program
        .to_str()
        .is_some_and(|p| shell_kind(p) == ShellKind::Cmd)
        || is_batch_program(program)
}

/// std runs a program as a batch file when the path it resolves ends in `.bat`
/// or `.cmd`, and tests a verbatim path as written. Windows' resolution drops
/// trailing dots and spaces and folds `.` and `..`, which is what
/// `path::absolute` returns. std looks a bare name up on PATH and also runs
/// `<path>.exe` instead when one exists; where that gives a different answer,
/// as for a path `absolute` cannot resolve, this one keeps std's encoder.
#[cfg(windows)]
fn is_batch_program(program: &OsStr) -> bool {
    let bytes = program.as_encoded_bytes();
    // std tests both verbatim forms as written; `absolute` keeps `\\?\` as it
    // is but would resolve `\??\` against the current drive.
    if bytes.starts_with(br"\\?\") || bytes.starts_with(br"\??\") {
        return has_batch_suffix(program);
    }
    std::path::absolute(program).map_or(true, |path| has_batch_suffix(path.as_os_str()))
}

/// Only Windows encodes, so elsewhere the name as given is all there is to test.
#[cfg(not(windows))]
fn is_batch_program(program: &OsStr) -> bool {
    has_batch_suffix(program)
}

/// std's test: `.bat` or `.cmd` at the end of the path, in any case.
fn has_batch_suffix(path: &OsStr) -> bool {
    let bytes = path.as_encoded_bytes();
    bytes.len().checked_sub(4).is_some_and(|start| {
        let tail = &bytes[start..];
        tail.eq_ignore_ascii_case(b".bat") || tail.eq_ignore_ascii_case(b".cmd")
    })
}

pub struct ChildCommand {
    inner: Command,
    /// Whether cmd.exe parses this program's command line; see [`parses_like_cmd`].
    /// Only the encoder reads it, and only Windows encodes.
    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    cmd_parsed: bool,
    #[cfg(any(windows, test))]
    parser: ArgvParser,
    /// The arguments as the caller passed them, and how each was sent. On Windows
    /// the command line carries their encoding instead, so they are kept for
    /// whoever reads the argv (see [`ChildCommand::args_as_written`]) and for
    /// [`ChildCommand::command_line_len`].
    written: Vec<(std::ffi::OsString, Sent)>,
}

impl ChildCommand {
    pub fn new<S: AsRef<OsStr>>(program: S) -> Self {
        let cmd_parsed = parses_like_cmd(program.as_ref());
        #[cfg(any(windows, test))]
        let parser = argv_parser(program.as_ref(), crate::core::user_env::var_os);
        Self {
            #[allow(clippy::disallowed_methods)] // the one place a child is built
            // nosemgrep: dynamic-command-execution -- program is a tool path rtk resolved itself, never a shell string
            inner: Command::new(program),
            cmd_parsed,
            #[cfg(any(windows, test))]
            parser,
            written: Vec::new(),
        }
    }

    /// Append one argument that must reach the child **literally**.
    ///
    /// This is the safe default: a pattern, a flag value, a regex. The argument
    /// is quoted whenever it holds a character Cygwin's `build_argv`/`globify`
    /// would reinterpret, which also stops the child from glob-expanding it.
    pub fn arg<S: AsRef<OsStr>>(&mut self, arg: S) -> &mut Self {
        self.push(arg.as_ref());
        self
    }

    pub fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        for arg in args {
            self.push(arg.as_ref());
        }
        self
    }

    /// Append a file operand that an MSYS child should **glob-expand itself**.
    ///
    /// It gets std's encoding, which quotes only for a space or a tab, so the
    /// child's `globify` expands `*.txt` as it does for a caller that does not
    /// glob. Only for an operand rtk would have expanded but could not fit on
    /// the command line expanded (see `operand_glob::for_child`): a pattern, a
    /// flag or a flag's value goes through [`ChildCommand::arg`].
    pub fn glob_arg<S: AsRef<OsStr>>(&mut self, arg: S) -> &mut Self {
        let arg = arg.as_ref();
        self.written.push((arg.to_owned(), Sent::ChildGlobs));
        self.inner.arg(arg);
        self
    }

    /// The length, in UTF-16 units and without the terminating NUL, of the
    /// command line std hands `CreateProcessW` for this program and these
    /// arguments: the program wrapped in `"`, then each argument after a space,
    /// encoded as it was sent. It fits while it is below [`COMMAND_LINE_LIMIT`].
    ///
    /// Exact for a program std starts directly. A batch file is run through
    /// `cmd.exe /c` with a command line of its own, which this does not model.
    #[cfg(any(windows, test))]
    pub(crate) fn command_line_len(&self) -> usize {
        let program = utf16_of(self.inner.get_program());
        let args: usize = self
            .written
            .iter()
            .map(|(arg, sent)| {
                let units = utf16_of(arg);
                1 + match sent {
                    Sent::Literal => self
                        .encoded(&units)
                        .map_or_else(|| std_encoded_len(&units), |encoded| encoded.len()),
                    Sent::ChildGlobs => std_encoded_len(&units),
                    Sent::Verbatim => units.len(),
                }
            })
            .sum();
        program.len() + 2 + args
    }

    /// An error naming the limit when the command line would not fit, where the
    /// spawn itself would only report `os error 206`. A program cmd.exe parses
    /// is left to std, whose batch command line this does not measure.
    #[cfg(any(windows, test))]
    fn check_command_line(&self) -> std::io::Result<()> {
        if self.cmd_parsed {
            return Ok(());
        }
        let len = self.command_line_len();
        if len < COMMAND_LINE_LIMIT {
            return Ok(());
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "the command line for {} would be {} characters with its terminating NUL, past \
                 Windows' limit of {COMMAND_LINE_LIMIT} ({})",
                self.inner.get_program().to_string_lossy(),
                len + 1,
                self.limit_hint()
            ),
        ))
    }

    /// What to do about a command line past the limit. bash hands an MSYS child its argv
    /// without one, so running from bash helps only when the child is one rtk left globs to;
    /// a native program such as `rg` hits the same limit when bash starts it (#4210).
    #[cfg(any(windows, test))]
    fn limit_hint(&self) -> &'static str {
        if self
            .written
            .iter()
            .any(|(_, sent)| matches!(sent, Sent::ChildGlobs))
        {
            "name fewer files, or run it from bash, which expands globs itself"
        } else {
            "name fewer files"
        }
    }

    /// The encoding this argument needs, or `None` to leave it to std.
    ///
    /// Only `raw_arg` and the path resolution behind the batch test
    /// ([`is_batch_program`]) are Windows-only, so the rest of the decision is
    /// made — and therefore asserted — on every platform. Keeping it out of the
    /// `#[cfg(windows)]` arm is deliberate: code that no target compiles is
    /// code that no test can reach.
    ///
    /// `None` for a program whose command line cmd.exe parses by its own rules
    /// (see [`parses_like_cmd`]).
    #[cfg(any(windows, test))]
    fn encoded(&self, units: &[u16]) -> Option<Vec<u16>> {
        if self.cmd_parsed {
            return None;
        }
        let needs = needs_quoting(units);
        let needs_wrapping = needs || has_any(units, &['\t', ' ']);
        match self.parser {
            ArgvParser::Msys { glob: true } => {
                return needs_wrapping.then(|| quote_arg_for_msys_child(units));
            }
            // Nothing can escape a `"` here, so such an argument is left to the
            // native encoding below.
            ArgvParser::Msys { glob: false } if !has_any(units, &['"']) => {
                return needs_wrapping.then(|| [&[QUOTE], units, &[QUOTE]].concat());
            }
            ArgvParser::Msys { glob: false } | ArgvParser::Native => {}
        }
        if is_unc_path(units) && needs_wrapping {
            // Wrapped whole, `globify` halves the leading `\\`; left bare, it
            // expands the globs and braces in it. With `\\` and the host's first
            // letter outside the quotes it still reads a DOS path, so it keeps
            // the `\\`, and everything after it is quoted.
            let (prefix, rest) = units.split_at(3);
            return Some([prefix, &quote_arg_for_child(rest)].concat());
        }
        needs.then(|| quote_arg_for_child(units))
    }

    /// What [`ChildCommand::arg`] hands a Windows child for `arg`, or `None`
    /// when std's own encoding applies, so a caller's tests can assert the
    /// bytes on every platform.
    #[cfg(test)]
    pub(crate) fn literal_encoding(&self, arg: &str) -> Option<String> {
        let units: Vec<u16> = arg.encode_utf16().collect();
        self.encoded(&units)
            .map(|encoded| String::from_utf16_lossy(&encoded))
    }

    #[cfg(windows)]
    fn push(&mut self, arg: &OsStr) {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        self.written.push((arg.to_owned(), Sent::Literal));
        let units: Vec<u16> = arg.encode_wide().collect();
        match self.encoded(&units) {
            Some(encoded) => {
                std::os::windows::process::CommandExt::raw_arg(
                    &mut self.inner,
                    std::ffi::OsString::from_wide(&encoded),
                );
            }
            None => {
                self.inner.arg(arg);
            }
        }
    }

    /// Unix: the argument vector reaches `execvp` verbatim, so there is nothing
    /// to encode.
    #[cfg(not(windows))]
    fn push(&mut self, arg: &OsStr) {
        self.written.push((arg.to_owned(), Sent::Literal));
        self.inner.arg(arg);
    }

    /// Append `arg` to the child's command line exactly as written, with no
    /// encoding at all. Only for cmd.exe's `/C` script: cmd reads the rest of
    /// its command line itself, so any escaping would reach it as text.
    #[cfg(windows)]
    pub(crate) fn verbatim_arg(&mut self, arg: &str) -> &mut Self {
        debug_assert!(
            self.cmd_parsed,
            "verbatim_arg is for a program cmd.exe parses"
        );
        self.written.push((arg.into(), Sent::Verbatim));
        std::os::windows::process::CommandExt::raw_arg(&mut self.inner, arg);
        self
    }

    /// The arguments as the caller passed them, for code that reads the argv
    /// (help detection). What std sends carries the encoding on Windows: `/?`
    /// reads back from it as `"/?"`.
    pub(crate) fn args_as_written(&self) -> impl Iterator<Item = &OsStr> {
        self.written.iter().map(|(arg, _)| arg.as_os_str())
    }

    // ---- plain forwards: nothing about these touches argument encoding ----

    #[cfg_attr(not(feature = "engine"), allow(dead_code))]
    pub fn current_dir<P: AsRef<std::path::Path>>(&mut self, dir: P) -> &mut Self {
        self.inner.current_dir(dir);
        self
    }

    pub fn env<K: AsRef<OsStr>, V: AsRef<OsStr>>(&mut self, k: K, v: V) -> &mut Self {
        self.inner.env(k, v);
        self
    }

    pub fn env_remove<K: AsRef<OsStr>>(&mut self, k: K) -> &mut Self {
        self.inner.env_remove(k);
        self
    }

    #[cfg_attr(not(feature = "engine"), allow(dead_code))]
    pub fn env_clear(&mut self) -> &mut Self {
        self.inner.env_clear();
        self
    }

    #[cfg_attr(not(feature = "engine"), allow(dead_code))]
    pub fn envs<I, K, V>(&mut self, vars: I) -> &mut Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        self.inner.envs(vars);
        self
    }

    /// Replace this process with the child. Returns only on failure.
    #[cfg(unix)]
    pub fn exec(&mut self) -> std::io::Error {
        std::os::unix::process::CommandExt::exec(&mut self.inner)
    }

    pub fn stdin<T: Into<Stdio>>(&mut self, cfg: T) -> &mut Self {
        self.inner.stdin(cfg);
        self
    }

    pub fn stdout<T: Into<Stdio>>(&mut self, cfg: T) -> &mut Self {
        self.inner.stdout(cfg);
        self
    }

    pub fn stderr<T: Into<Stdio>>(&mut self, cfg: T) -> &mut Self {
        self.inner.stderr(cfg);
        self
    }

    pub fn output(&mut self) -> std::io::Result<Output> {
        #[cfg(windows)]
        self.check_command_line()?;
        self.inner.output()
    }

    pub fn status(&mut self) -> std::io::Result<ExitStatus> {
        #[cfg(windows)]
        self.check_command_line()?;
        self.inner.status()
    }

    pub fn spawn(&mut self) -> std::io::Result<Child> {
        #[cfg(windows)]
        self.check_command_line()?;
        self.inner.spawn()
    }

    pub fn get_program(&self) -> &OsStr {
        self.inner.get_program()
    }

    #[cfg(test)]
    pub(crate) fn get_args(&self) -> std::process::CommandArgs<'_> {
        self.inner.get_args()
    }

    #[cfg(test)]
    pub(crate) fn get_envs(&self) -> std::process::CommandEnvs<'_> {
        self.inner.get_envs()
    }
}

#[cfg(test)]
impl ChildCommand {
    /// Isolates the git rtk spawns itself in a test, as
    /// `test_isolation::isolate_git_config` does: it touches the environment
    /// alone, so no argument gets around the encoding.
    pub(crate) fn isolate_git_config(&mut self) -> &mut Self {
        crate::core::test_isolation::isolate_git_config(&mut self.inner);
        self
    }
}

impl std::fmt::Debug for ChildCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.inner, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    /// `quote_arg_for_child` over text, for readable expectations.
    fn quote(s: &str) -> String {
        String::from_utf16_lossy(&quote_arg_for_child(&utf16(s)))
    }

    fn needs(s: &str) -> bool {
        needs_quoting(&utf16(s))
    }

    // ===== Child-process argument quoting (issue #3727) =====

    #[test]
    fn test_quote_arg_wraps_a_quote_with_no_space_around_it() {
        assert_eq!(quote(r#"a"b"#), r#""a\"b""#);
    }

    #[test]
    fn test_quote_arg_wraps_the_reported_json_key_pattern() {
        // `rtk grep -c '"type"' file`, the shape reported in #3727.
        assert_eq!(quote(r#""type""#), r#""\"type\"""#);
    }

    #[test]
    fn test_quote_arg_wraps_repeated_quotes() {
        assert_eq!(quote(r#"a""b"#), r#""a\"\"b""#);
    }

    #[test]
    fn test_quote_arg_doubles_backslash_runs_before_a_quote() {
        assert_eq!(quote(r#"a\"b"#), r#""a\\\"b""#);
        assert_eq!(quote(r#"a\\"b"#), r#""a\\\\\"b""#);
    }

    #[test]
    fn test_quote_arg_doubles_a_trailing_backslash_run() {
        assert_eq!(quote(r#"a"b\"#), r#""a\"b\\""#);
    }

    #[test]
    fn test_quote_arg_keeps_backslashes_that_precede_ordinary_text() {
        assert_eq!(quote(r#"C:\a\b "x""#), r#""C:\a\b \"x\"""#);
    }

    /// Pins the one case where these bytes are exact for a native child but not
    /// for an MSYS one: inside the quotes Cygwin's `globify` collapses `\\`
    /// to `\`, so MSYS grep would receive `\(` and `C:\Temp (x86)` for these two
    /// (verified against msys2-runtime's own `build_argv`/`globify`). A native
    /// child, which parses by the MSVCRT rules, receives them intact; a child
    /// recognised as MSYS gets [`quote_arg_for_msys_child`] instead.
    #[test]
    fn test_quote_arg_keeps_a_backslash_run_before_ordinary_text() {
        assert_eq!(quote(r"\\("), r#""\\(""#);
        assert_eq!(quote(r"C:\\Temp (x86)"), r#""C:\\Temp (x86)""#);
    }

    // ===== MSYS/Cygwin children (#5579) =====

    /// A directory laid out with `files`, all empty.
    fn layout(files: &[&str]) -> tempfile::TempDir {
        let root = tempfile::tempdir().expect("temp dir");
        for file in files {
            let path = root.path().join(file);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("create dir");
            std::fs::write(path, "").expect("write file");
        }
        root
    }

    fn encoding(program: &std::path::Path, options: Option<&str>, arg: &str) -> Option<String> {
        // nosemgrep: dynamic-command-execution -- a path in a temp dir, never spawned
        let mut cmd = ChildCommand::new(program);
        cmd.parser = argv_parser(program.as_os_str(), |_| options.map(Into::into));
        cmd.literal_encoding(arg)
    }

    #[test]
    fn an_msys_child_gets_every_backslash_doubled_in_a_wrapped_argument() {
        let root = layout(&["msys-2.0.dll"]);
        let grep = root.path().join("grep.exe");
        for (arg, sent) in [
            (r"C:\\U*sers", r#""C:\\\\U*sers""#),
            (r"a\*b", r#""a\\*b""#),
            (r"C:\\Temp dir", r#""C:\\\\Temp dir""#),
            (r"\\srv\a*", r#""\\\\srv\\a*""#),
            (r#"a\"b"#, r#""a\\\"b""#),
            ("a b\\", r#""a b\\""#),
            ("a\tb", "\"a\tb\""),
        ] {
            assert_eq!(encoding(&grep, None, arg).as_deref(), Some(sent), "{arg:?}");
        }
    }

    #[test]
    fn an_msys_child_gets_no_wrapping_it_does_not_need() {
        let root = layout(&["msys-2.0.dll"]);
        let grep = root.path().join("grep.exe");
        for options in [None, Some("noglob")] {
            for arg in ["-c", r"a\.b", r"a\\b", r"\\srv\share", ""] {
                assert_eq!(encoding(&grep, options, arg), None, "{arg:?} {options:?}");
            }
        }
    }

    #[test]
    fn an_msys_child_under_noglob_is_wrapped_with_nothing_doubled() {
        let root = layout(&["msys-2.0.dll"]);
        let grep = root.path().join("grep.exe");
        for (arg, sent) in [
            (r"C:\\U*sers", r#""C:\\U*sers""#),
            (r"\\srv\a b", r#""\\srv\a b""#),
            ("it's\\", r#""it's\""#),
            // Nothing escapes a `"` there, so the native encoding stays.
            (r#"a\"b"#, r#""a\\\"b""#),
        ] {
            assert_eq!(
                encoding(&grep, Some("noglob"), arg).as_deref(),
                Some(sent),
                "{arg:?}"
            );
        }
    }

    #[test]
    fn globbing_follows_the_last_setting_in_the_runtime_options() {
        for on in [
            "",
            "winsymlinks:nativestrict",
            "glob",
            "glob:ignorecase",
            "noglob glob",
            "noglobstar",
        ] {
            assert!(globbing_enabled(on), "{on:?}");
        }
        for off in [
            "noglob",
            "NoGlob",
            "-glob",
            "glob=",
            "noglob:ignorecase",
            "glob winsymlinks\tnoglob",
        ] {
            assert!(!globbing_enabled(off), "{off:?}");
        }
    }

    #[test]
    fn the_runtime_is_told_from_the_dll_the_program_loads() {
        let parser = |files: &[&str], program: &str, set: &str| {
            let root = layout(files);
            argv_parser(root.path().join(program).as_os_str(), |var| {
                (var == set).then(|| "noglob".into())
            })
        };
        let msys = ["usr/bin/msys-2.0.dll", "bin/x", "cmd/x"];
        for (files, program, var) in [
            (&msys[..], "usr/bin/grep.exe", "MSYS"),
            (&msys[..], "bin/sh.exe", "MSYS"),
            (&msys[..], "bin/Bash.exe", "MSYS"),
            (&["bin/cygwin1.dll"][..], "bin/grep.exe", "CYGWIN"),
        ] {
            assert_eq!(
                parser(files, program, ""),
                ArgvParser::Msys { glob: true },
                "{program}"
            );
            assert_eq!(
                parser(files, program, var),
                ArgvParser::Msys { glob: false },
                "{program} reads {var}"
            );
        }
        for program in ["cmd/git.exe", "bin/git.exe"] {
            assert_eq!(parser(&msys, program, ""), ArgvParser::Native, "{program}");
        }
    }

    #[test]
    fn new_detects_an_msys_program() {
        let root = layout(&["msys-2.0.dll"]);
        // nosemgrep: dynamic-command-execution -- a path in a temp dir, never spawned
        let cmd = ChildCommand::new(root.path().join("grep.exe"));
        assert_eq!(cmd.parser, ArgvParser::Msys { glob: true });
    }

    #[test]
    fn a_batch_shim_beside_the_msys_dll_stays_on_stds_encoder() {
        let root = layout(&["msys-2.0.dll"]);
        let shim = root.path().join("tool.cmd");
        assert_eq!(encoding(&shim, None, r"a\*b"), None);
    }

    #[test]
    fn test_quote_arg_keeps_a_space_inside_the_wrapping() {
        assert_eq!(quote(r#"a b "c""#), r#""a b \"c\"""#);
    }

    #[test]
    fn shell_kind_ignores_case_extension_and_directory() {
        for cmd in [
            r"C:\Windows\System32\cmd.exe",
            "CMD",
            "cmd",
            "Cmd.EXE",
            "cmd.exe",
        ] {
            assert_eq!(shell_kind(cmd), ShellKind::Cmd, "{cmd:?}");
        }
        assert_eq!(shell_kind("/usr/bin/cmd"), ShellKind::Cmd);
        for pwsh in [
            r"C:\Program Files\PowerShell\7\pwsh.exe",
            "PowerShell.exe",
            "pwsh",
        ] {
            assert_eq!(shell_kind(pwsh), ShellKind::PowerShell, "{pwsh:?}");
        }
        for posix in [
            "/bin/bash",
            r"C:\msys64\usr\bin\bash.exe",
            "cmd.sh",
            "cmdx",
            "sh",
        ] {
            assert_eq!(shell_kind(posix), ShellKind::Posix, "{posix:?}");
        }
    }

    #[test]
    fn forwards_ordinary_arguments_unchanged() {
        let mut cmd = ChildCommand::new("grep");
        cmd.args(["-c", "pattern", "file.txt"]);
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, ["-c", "pattern", "file.txt"]);
    }

    #[test]
    fn cmd_parsed_programs_are_recognised_by_name() {
        for program in [
            r"C:\Windows\System32\cmd.exe",
            "cmd",
            "CMD.EXE",
            "foo.CMD",
            "gradlew.bat",
        ] {
            assert!(parses_like_cmd(OsStr::new(program)), "{program:?}");
        }
        for program in [
            "/usr/bin/grep",
            r"C:\msys64\usr\bin\bash.exe",
            "cmdx",
            "grep",
        ] {
            assert!(!parses_like_cmd(OsStr::new(program)), "{program:?}");
        }
    }

    #[test]
    fn a_batch_suffix_is_matched_as_std_matches_it() {
        for path in [".cmd", "C:.bat", r"C:\tools\x.bat", "x.bat", "X.CMD"] {
            assert!(has_batch_suffix(OsStr::new(path)), "{path:?}");
        }
        for path in ["", "bat", "x.bat.", "x.bat.exe", "x.batch"] {
            assert!(!has_batch_suffix(OsStr::new(path)), "{path:?}");
        }
    }

    /// Paths Windows resolves to one ending in `.bat` or `.cmd`.
    #[cfg(windows)]
    const RESOLVED_BATCH: &[&str] = &[
        r"C:\tools\.cmd",
        r"C:\tools\x.bat ",
        r"C:\tools\x.bat.",
        r"C:\tools\x.bat. .",
        r"C:\tools\x.bat\.",
    ];

    /// `RESOLVED_BATCH` are batch files; the second list resolves to no
    /// `.bat` or `.cmd` ending.
    #[cfg(windows)]
    #[test]
    fn a_batch_program_is_decided_on_the_path_windows_resolves() {
        for program in RESOLVED_BATCH {
            assert!(parses_like_cmd(OsStr::new(program)), "{program:?}");
        }
        for program in [
            r"\??\C:\tools\x.bat.",
            r"\\?\C:\tools\x.bat.",
            r"C:\tools\x.bat\..",
            r"C:\tools\x.exe",
        ] {
            assert!(!parses_like_cmd(OsStr::new(program)), "{program:?}");
        }
        // `absolute` cannot resolve an empty path, which stays on std's encoder.
        assert!(parses_like_cmd(OsStr::new("")));
    }

    #[test]
    fn cmd_itself_is_left_on_stds_encoder_whatever_the_argument() {
        // `rtk proxy cmd /c echo (hi)` must reach cmd.exe as `(hi)`, not `"(hi)"`.
        for program in [r"C:\Windows\System32\cmd.exe", "cmd", "Cmd.exe"] {
            for arg in [r#""type""#, "(hi)", "*.rs", "it's", "~/src"] {
                assert_eq!(
                    ChildCommand::new(program).literal_encoding(arg),
                    None,
                    "{arg:?} to {program:?} must stay on std's encoder"
                );
            }
        }
        assert_eq!(
            ChildCommand::new("grep")
                .literal_encoding("(hi)")
                .as_deref(),
            Some(r#""(hi)""#)
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn re_encodes_only_arguments_cygwin_would_reinterpret() {
        let mut cmd = ChildCommand::new("grep");
        cmd.args(["-c", r#""type""#, "*.rs", "q.jsonl"]);
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, ["-c", r#""\"type\"""#, r#""*.rs""#, "q.jsonl"]);
    }

    /// What std sends carries the encoding; what the caller wrote is kept
    /// apart for code that reads the argv.
    #[cfg(windows)]
    #[test]
    fn args_as_written_are_kept_apart_from_the_encoding() {
        let mut cmd = ChildCommand::new("grep");
        cmd.arg("/?");
        let written: Vec<_> = cmd.args_as_written().collect();
        assert_eq!(written, [OsStr::new("/?")]);
        let sent: Vec<_> = cmd.get_args().collect();
        assert_eq!(sent, [OsStr::new(r#""/?""#)]);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn batch_shims_stay_on_stds_encoding() {
        // cmd.exe parses by its own rules, so `raw_arg` must not be used there.
        for program in RESOLVED_BATCH.iter().chain(&["gradlew.bat"]) {
            // nosemgrep: dynamic-command-execution -- test programs, the literals in RESOLVED_BATCH and above
            let mut cmd = ChildCommand::new(program);
            cmd.arg(r#""type""#);
            let args: Vec<_> = cmd.get_args().collect();
            assert_eq!(args, [r#""type""#], "{program:?}");
        }
    }

    // `needs_quoting` decides the whole encoding on Windows, where neither the
    // Linux nor the macOS job compiles the branch that calls it. It is a pure
    // function, so it is asserted directly and everywhere.

    #[test]
    fn literal_operands_quote_every_character_cygwin_reinterprets() {
        // Listed here rather than read from `CYGWIN_REINTERPRETED`, so dropping a
        // character from that set fails this test instead of shrinking it.
        for c in ['"', '\'', '(', ')', '*', '?', '[', '{', '}'] {
            let arg = format!("a{c}b");
            assert!(
                needs(&arg),
                "{arg:?} reaches Cygwin's build_argv intact only when quoted"
            );
        }
    }

    #[test]
    fn literal_operands_quote_a_leading_tilde_only() {
        assert!(needs("~/src"));
        assert!(!needs("a~b"));
    }

    #[test]
    fn literal_operands_leave_ordinary_text_alone() {
        for arg in ["-c", "a-b_c.d", "café", "file.txt", "grep", "pattern"] {
            assert!(!needs(arg), "{arg:?} needs no quoting");
        }
    }

    // `encoded` is the whole decision: what the child actually receives. These
    // run everywhere, so a regression does not need a Windows runner to show up.

    fn encoding_of(program: &str, arg: &str) -> Option<String> {
        // nosemgrep: dynamic-command-execution -- builds an argument, spawns nothing
        ChildCommand::new(program).literal_encoding(arg)
    }

    #[test]
    fn a_literal_operand_is_wrapped_so_the_child_cannot_reinterpret_it() {
        assert_eq!(
            encoding_of("grep", r#""type""#).as_deref(),
            Some(r#""\"type\"""#)
        );
        assert_eq!(encoding_of("grep", "it's").as_deref(), Some(r#""it's""#));
        assert_eq!(encoding_of("tree", "*.rs").as_deref(), Some(r#""*.rs""#));
    }

    #[test]
    fn a_batch_shim_is_left_on_stds_encoder_whatever_the_argument() {
        // cmd.exe parses its own command line, and std's `make_bat_command_line`
        // is what keeps CVE-2024-24576 closed, so nothing here may use raw_arg.
        for arg in [r#""type""#, "*.rs", "a\"b", "it's", "~/src"] {
            assert_eq!(
                encoding_of("gradlew.bat", arg),
                None,
                "{arg:?} on a .bat shim must stay on std's encoder"
            );
            assert_eq!(encoding_of("mvnw.cmd", arg), None);
        }
    }

    #[test]
    fn an_unpaired_surrogate_is_quoted_like_any_other_text() {
        // #4116: a Windows argument need not be valid UTF-16, and the rules
        // work on its code units, so it is still protected from the child.
        let arg = [u16::from(b'('), 0xD800, u16::from(b')')];
        let encoded = ChildCommand::new("grep").encoded(&arg);
        assert_eq!(
            encoded,
            Some(vec![
                u16::from(b'"'),
                u16::from(b'('),
                0xD800,
                u16::from(b')'),
                u16::from(b'"'),
            ])
        );
    }

    #[test]
    fn a_leading_at_sign_is_quoted_so_it_is_not_a_response_file() {
        // `build_argv` replaces an unquoted `@file` by the file's contents.
        assert_eq!(encoding_of("grep", "@x").as_deref(), Some(r#""@x""#));
        assert_eq!(encoding_of("grep", "a@x"), None);
    }

    #[test]
    fn a_regex_escaping_a_bracket_reaches_the_child_intact() {
        // Unquoted, `globify` reads `\[` as a `GLOB_QUOTE` escape and drops the
        // backslash: `^\[TAG\]` arrives as the class `^[TAG]` and matches other
        // lines (#4102), and `^\[T` as an unmatched `[`. Wrapped, the backslashes
        // stay single, since none precedes a quote or ends the argument.
        assert_eq!(
            encoding_of("grep", r"^\[TAG\]").as_deref(),
            Some(r#""^\[TAG\]""#)
        );
        assert_eq!(encoding_of("grep", r"^\[T").as_deref(), Some(r#""^\[T""#));
    }

    #[test]
    fn a_backslash_with_no_metacharacter_is_left_alone() {
        // `globify` only reads a backslash as an escape inside `glob()`, which it
        // calls only for a word holding a metacharacter, so these arrive as typed.
        for arg in [r"\$HOME", r"\bword\b", r"a\.b", r"src\main.rs"] {
            assert_eq!(encoding_of("grep", arg), None, "{arg:?}");
        }
    }

    #[test]
    fn a_unc_path_keeps_its_leading_backslashes_outside_the_quotes() {
        // Each checked against Cygwin's `build_argv`/`globify` and the MSVCRT
        // rules: both kinds of child receive the argument as written.
        for (arg, sent) in [
            ("\\\\srv\\my\tshare\\x", "\\\\s\"rv\\my\tshare\\x\""),
            (r"\\srv\my share\x", r#"\\s"rv\my share\x""#),
            (r"\\srv\share\*.rs", r#"\\s"rv\share\*.rs""#),
            (r"\\srv\share\it's", r#"\\s"rv\share\it's""#),
            (r#"\\srv\share\q"x"#, r#"\\s"rv\share\q\"x""#),
            (r"\\srv\share\x(1)", r#"\\s"rv\share\x(1)""#),
            (r"\\srv\share\x(1)\", r#"\\s"rv\share\x(1)\\""#),
            (r"\\srv\share\{a,b}", r#"\\s"rv\share\{a,b}""#),
        ] {
            assert_eq!(encoding_of("grep", arg).as_deref(), Some(sent), "{arg:?}");
        }
    }

    #[test]
    fn a_plain_unc_path_is_left_to_std() {
        assert_eq!(encoding_of("grep", r"\\srv\share\x"), None);
        assert_eq!(encoding_of("grep", r"\\srv\share\"), None);
    }

    #[test]
    fn a_double_backslash_non_dos_path_is_wrapped_whole() {
        // `globify` reads none of these as a DOS path, so the split would not
        // hold; wrapping keeps a native child exact.
        for (arg, sent) in [
            (r"\\1srv\share\x(1)", r#""\\1srv\share\x(1)""#),
            (r"\\?\C:\x(1)", r#""\\?\C:\x(1)""#),
            (r"\\srv(1)", r#""\\srv(1)""#),
        ] {
            assert_eq!(encoding_of("grep", arg).as_deref(), Some(sent), "{arg:?}");
        }
        // With only a space or a tab std does the wrapping, whole as well.
        assert_eq!(encoding_of("grep", r"\\1srv\my share\x"), None);
        assert_eq!(encoding_of("grep", "\\\\1srv\\my\tshare\\x"), None);
    }

    #[test]
    fn std_encoded_len_follows_stds_append_arg() {
        for (arg, sent) in [
            ("", r#""""#),
            ("a", "a"),
            ("a b", r#""a b""#),
            ("a\tb", "\"a\tb\""),
            (r#"a"b"#, r#"a\"b"#),
            (r#"a\"b"#, r#"a\\\"b"#),
            (r"a b\", r#""a b\\""#),
            (r"\\x", r"\\x"),
            ("*.rs", "*.rs"),
        ] {
            assert_eq!(std_encoded_len(&utf16(arg)), sent.len(), "{arg:?} → {sent}");
        }
    }

    #[test]
    fn command_line_len_counts_each_argument_as_it_was_sent() {
        let mut cmd = ChildCommand::new("grep");
        // `"grep"`
        assert_eq!(cmd.command_line_len(), 6);
        // ` "*.rs"`: quoted, so the child takes it literally.
        cmd.arg("*.rs");
        assert_eq!(cmd.command_line_len(), 6 + 7);
        // ` *.rs`: std's encoding, for the child to glob.
        cmd.glob_arg("*.rs");
        assert_eq!(cmd.command_line_len(), 6 + 7 + 5);
        // ` "a b"`
        cmd.glob_arg("a b");
        assert_eq!(cmd.command_line_len(), 6 + 7 + 5 + 6);
        let written: Vec<_> = cmd.args_as_written().collect();
        assert_eq!(written, ["*.rs", "*.rs", "a b"]);
    }

    /// A wrapped argument has every backslash doubled for an MSYS child and not for a native
    /// one, and the length counts what each is sent.
    #[test]
    fn command_line_len_counts_an_msys_childs_own_encoding() {
        let root = layout(&["msys-2.0.dll"]);
        let added = |program: &str| {
            // nosemgrep: dynamic-command-execution -- a path in a temp dir, never spawned
            let mut cmd = ChildCommand::new(root.path().join(program));
            let before = cmd.command_line_len();
            cmd.arg(r"a\b c");
            cmd.command_line_len() - before
        };
        assert_eq!(added("grep.exe"), r#" "a\\b c""#.len());
        assert_eq!(added("native/grep.exe"), r#" "a\b c""#.len());
    }

    #[test]
    fn a_command_line_past_the_limit_is_refused_with_the_limit_named() {
        // `"grep"` and a space take 7 units; the NUL needs one more.
        let fits = "a".repeat(COMMAND_LINE_LIMIT - 7 - 1);
        let mut cmd = ChildCommand::new("grep");
        cmd.arg(&fits);
        assert_eq!(cmd.command_line_len(), COMMAND_LINE_LIMIT - 1);
        assert!(cmd.check_command_line().is_ok());

        let mut cmd = ChildCommand::new("grep");
        cmd.arg(format!("{fits}a"));
        let err = cmd
            .check_command_line()
            .expect_err("one unit past the limit");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        let message = err.to_string();
        assert!(message.contains("32768 characters"), "{message}");
        assert!(message.contains("limit of 32767"), "{message}");

        // cmd.exe builds a batch file's command line itself; std reports it.
        let mut cmd = ChildCommand::new("gradlew.bat");
        cmd.arg(format!("{fits}a"));
        assert!(cmd.check_command_line().is_ok());
    }

    /// Every way of starting the child checks the line first, so each names the limit where the
    /// spawn would only say `os error 206`. `hostname` exists on every Windows; past the limit
    /// it is never started.
    #[cfg(windows)]
    #[test]
    fn output_status_and_spawn_each_refuse_a_line_past_the_limit() {
        let past = || {
            let mut cmd = ChildCommand::new("hostname");
            cmd.arg("a".repeat(COMMAND_LINE_LIMIT));
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
            cmd
        };
        let refused = |err: std::io::Error| {
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{err}");
            assert!(err.to_string().contains("limit of 32767"), "{err}");
        };
        refused(past().output().expect_err("output past the limit"));
        refused(past().status().expect_err("status past the limit"));
        refused(past().spawn().expect_err("spawn past the limit"));
    }

    /// The length model against Windows itself: a command line one unit below the limit
    /// spawns, one at the limit fails with `ERROR_FILENAME_EXCED_RANGE` (206). The inner
    /// `Command` is spawned directly, past the check under test.
    #[cfg(windows)]
    #[test]
    fn command_line_len_is_exact_at_windows_limit() {
        // std writes the program to the command line as given and finds it on PATH, so a
        // bare name is measured exactly like a path.
        let program = "hostname";
        // One argument std quotes and escapes, one rtk quotes, then padding to the limit.
        let build = |extra: usize| {
            let mut cmd = ChildCommand::new(program);
            cmd.glob_arg(r#"a b"c\"#).arg("*.rs");
            let pad = COMMAND_LINE_LIMIT - 1 - cmd.command_line_len() - 1 + extra;
            cmd.arg("x".repeat(pad));
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
            cmd
        };
        let mut fits = build(0);
        assert_eq!(fits.command_line_len(), COMMAND_LINE_LIMIT - 1);
        let mut child = fits
            .inner
            .spawn()
            .expect("a line one unit below the limit spawns");
        child.wait().expect("hostname exits");

        let mut over = build(1);
        let err = over
            .inner
            .spawn()
            .expect_err("a line at the limit does not");
        assert_eq!(err.raw_os_error(), Some(206), "{err}");
    }

    /// bash starts an MSYS child without the limit but a native program with it, so the refusal
    /// suggests bash only when rtk left globs to the child.
    #[test]
    fn the_limit_hint_suggests_bash_only_for_a_child_left_globs() {
        let mut native = ChildCommand::new("rg");
        native.arg("*.txt");
        assert_eq!(native.limit_hint(), "name fewer files");

        let mut msys = ChildCommand::new("wc");
        msys.arg("-l").glob_arg("*.txt");
        assert_eq!(
            msys.limit_hint(),
            "name fewer files, or run it from bash, which expands globs itself"
        );
    }

    #[test]
    fn a_line_break_is_quoted_so_it_does_not_split_the_argument() {
        assert_eq!(encoding_of("grep", "a\nb").as_deref(), Some("\"a\nb\""));
        assert_eq!(encoding_of("grep", "a\rb").as_deref(), Some("\"a\rb\""));
    }
}
