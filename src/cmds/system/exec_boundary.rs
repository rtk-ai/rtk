//! Filter the command that runs behind an exec boundary.
//!
//! `docker exec`, `docker compose exec`, `podman exec`, `kubectl exec`, `oc exec`,
//! `ssh host cmd`, `nix shell|develop -c` and an Ansible ad-hoc command print the
//! stdout of a command rtk never sees as its own argv. This module finds that
//! inner argv, and when it is a command whose filter reads its raw stdout
//! (`find`/`fd`, `grep`/`rg`), runs the outer command unchanged and
//! applies that filter to the captured stdout. Nothing is injected on the far
//! side, so it works where rtk is not installed.
//!
//! Fail closed: an undeclared flag before the inner argv, a TTY or detached
//! session, a remote string that a shell would reinterpret (`;`, `|`, `$`,
//! quotes, globs), or an inner command whose output shape was changed by a flag
//! (`find -printf`, `grep -c`) leaves the command on today's
//! path: the TOML filter, or a streaming passthrough.

use std::ffi::OsString;
use std::path::Path;

use anyhow::Result;

use crate::core::arg_tokenizer::{self, Dialect, Flag, Grammar, Token, TokenKind, ValueSpec};
use crate::core::runner::{self, RunOptions};
use crate::core::tracking::args_display;
use crate::core::utils::{ChildArgExt, resolved_command};

use super::{find_cmd, pipe_cmd, search};

const VALUE: ValueSpec = ValueSpec::value();

/// Run `tool` and filter its stdout when `args` cross an exec boundary.
/// Otherwise stream the command unchanged.
pub(crate) fn run_or_passthrough(tool: &str, args: &[OsString], verbose: u8) -> Result<i32> {
    match owned_argv(tool, args).filter(|argv| boundary_filter(argv).is_some()) {
        Some(argv) => run_filtered_tool(tool, args, argv, verbose),
        None => runner::run_passthrough(tool, args, verbose),
    }
}

/// Whether `argv` crosses an exec boundary into a command this module filters.
/// The rewrite rules marked `exec_boundary` ask this, so the hook rewrites
/// exactly what the runner will filter.
pub(crate) fn filters_inner_command(argv: &[String]) -> bool {
    !argv.is_empty() && boundary_filter(argv).is_some()
}

/// Fallback path for tools that are not clap subcommands (`ssh`, `podman`,
/// `ansible`). `None` means the caller keeps its existing path.
pub(crate) fn run_if_boundary(args: &[String]) -> Result<Option<i32>> {
    if args.is_empty() || boundary_filter(args).is_none() {
        return Ok(None);
    }
    let rest: Vec<OsString> = args[1..].iter().map(OsString::from).collect();
    Ok(Some(run_filtered_tool(&args[0], &rest, args.to_vec(), 0)?))
}

fn run_filtered_tool(tool: &str, args: &[OsString], argv: Vec<String>, verbose: u8) -> Result<i32> {
    if verbose > 0 {
        eprintln!("rtk: filtering output past an exec boundary ({tool})");
    }
    let mut cmd = resolved_command(tool);
    cmd.child_args(args);
    runner::run_filtered(
        cmd,
        tool,
        &args_display(args),
        move |stdout| apply(&argv, stdout).unwrap_or_else(|| stdout.to_string()),
        RunOptions::stdout_only().inherit_stdin(),
    )
}

fn owned_argv(tool: &str, args: &[OsString]) -> Option<Vec<String>> {
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push(tool.to_string());
    for arg in args {
        argv.push(arg.to_str()?.to_string());
    }
    Some(argv)
}

fn boundary_filter(argv: &[String]) -> Option<fn(&str) -> String> {
    command_filter(&inner_command(argv)?)
}

fn apply(argv: &[String], stdout: &str) -> Option<String> {
    let filter = boundary_filter(argv)?;
    if program(argv.first()?) == "ansible" {
        return Some(filter_ansible(filter, stdout));
    }
    Some(filter(stdout))
}

/// The argv the outer command runs on the far side, when it can be read.
fn inner_command(argv: &[String]) -> Option<Vec<String>> {
    let rest = argv.get(1..)?;
    match program(argv.first()?) {
        "docker" => docker_inner(rest).map(<[String]>::to_vec),
        "podman" => podman_inner(rest).map(<[String]>::to_vec),
        "kubectl" | "oc" => kubectl_inner(rest).map(<[String]>::to_vec),
        "nix" => nix_inner(rest).map(<[String]>::to_vec),
        "ssh" => ssh_inner(rest),
        "ansible" => ansible_inner(rest),
        _ => None,
    }
}

fn program(argv0: &str) -> &str {
    let base = Path::new(argv0)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(argv0);
    base.strip_suffix(".exe").unwrap_or(base)
}

/// The filter for an inner command whose stdout it reads as printed. A flag
/// that changes that shape leaves the output alone.
fn command_filter(inner: &[String]) -> Option<fn(&str) -> String> {
    let args = inner.get(1..)?;
    let name = match program(inner.first()?) {
        "find" if find_cmd::prints_paths(args) => "find",
        "fd" => "find",
        "grep" if search::prints_match_lines(search::Engine::Grep, args) => "grep",
        "rg" if search::prints_match_lines(search::Engine::Rg, args) => "grep",
        _ => return None,
    };
    pipe_cmd::resolve_filter(name)
}

// --- shared scan -------------------------------------------------------------

/// The flags before the first operand, and that operand's index in `args`. A
/// `--` makes the argument after it the operand. `None` when an undeclared
/// flag comes first.
struct Scan<'a> {
    flags: Vec<Token<'a>>,
    operand: Option<usize>,
}

fn scan<'a>(args: &'a [String], grammar: &Grammar) -> Option<Scan<'a>> {
    let mut flags = Vec::new();
    for token in arg_tokenizer::tokenize_grammar(args, grammar) {
        match token.kind {
            TokenKind::DashDash => {
                let next = token.source_index + 1;
                let operand = (next < args.len()).then_some(next);
                return Some(Scan { flags, operand });
            }
            TokenKind::Positional if token.is_free_positional() => {
                let operand = Some(token.source_index);
                return Some(Scan { flags, operand });
            }
            TokenKind::Positional => {}
            TokenKind::Long | TokenKind::Short => {
                // An undeclared flag may take a value: the operand is unknown.
                token.flag()?;
                flags.push(token);
            }
        }
    }
    Some(Scan {
        flags,
        operand: None,
    })
}

fn non_empty(args: &[String]) -> Option<&[String]> {
    if args.is_empty() { None } else { Some(args) }
}

// --- docker / docker compose / podman ---------------------------------------

/// `docker --help` (Docker 27).
const DOCKER_GLOBAL: &[Flag] = &[
    Flag::long("config").takes(VALUE),
    Flag::pair("c", "context").takes(VALUE),
    Flag::pair("D", "debug"),
    Flag::pair("H", "host").takes(VALUE),
    Flag::pair("l", "log-level").takes(VALUE),
    Flag::long("tls"),
    Flag::long("tlscacert").takes(VALUE),
    Flag::long("tlscert").takes(VALUE),
    Flag::long("tlskey").takes(VALUE),
    Flag::long("tlsverify"),
];
const DOCKER_GRAMMAR: Grammar = Grammar::new(Dialect::Posix, &[DOCKER_GLOBAL]);

const DETACH: Flag = Flag::pair("d", "detach");
const TTY: Flag = Flag::pair("t", "tty");

/// `docker exec --help`. Detached and TTY sessions are refused: the first
/// prints nothing to filter, the second a terminal stream.
const DOCKER_EXEC: &[Flag] = &[
    DETACH,
    Flag::long("detach-keys").takes(VALUE),
    Flag::pair("e", "env").takes(VALUE),
    Flag::long("env-file").takes(VALUE),
    Flag::pair("i", "interactive"),
    Flag::long("privileged"),
    TTY,
    Flag::pair("u", "user").takes(VALUE),
    Flag::pair("w", "workdir").takes(VALUE),
];
const DOCKER_EXEC_GRAMMAR: Grammar = Grammar::new(Dialect::Posix, &[DOCKER_EXEC]);
const SESSION_REFUSED: &[Flag] = &[DETACH, TTY];

/// `docker compose --help` (Compose v2).
const COMPOSE_GLOBAL: &[Flag] = &[
    Flag::long("all-resources"),
    Flag::long("ansi").takes(VALUE),
    Flag::long("compatibility"),
    Flag::long("dry-run"),
    Flag::long("env-file").takes(VALUE),
    Flag::pair("f", "file").takes(VALUE),
    Flag::long("parallel").takes(VALUE),
    Flag::long("profile").takes(VALUE),
    Flag::long("progress").takes(VALUE),
    Flag::long("project-directory").takes(VALUE),
    Flag::pair("p", "project-name").takes(VALUE),
];
const COMPOSE_GRAMMAR: Grammar = Grammar::new(Dialect::Posix, &[COMPOSE_GLOBAL]);

/// `docker compose exec --help`. `-T` is the non-TTY spelling agents use.
const COMPOSE_EXEC: &[Flag] = &[
    DETACH,
    Flag::pair("e", "env").takes(VALUE),
    Flag::long("index").takes(VALUE),
    Flag::pair("i", "interactive"),
    Flag::pair("T", "no-TTY"),
    Flag::long("privileged"),
    TTY,
    Flag::pair("u", "user").takes(VALUE),
    Flag::pair("w", "workdir").takes(VALUE),
];
const COMPOSE_EXEC_GRAMMAR: Grammar = Grammar::new(Dialect::Posix, &[COMPOSE_EXEC]);

/// `podman --help` (podman 5), the options a remote or rootless exec uses.
const PODMAN_GLOBAL: &[Flag] = &[
    Flag::pair("c", "connection").takes(VALUE),
    Flag::long("identity").takes(VALUE),
    Flag::long("log-level").takes(VALUE),
    Flag::long("module").takes(VALUE),
    Flag::pair("r", "remote"),
    Flag::long("root").takes(VALUE),
    Flag::long("runroot").takes(VALUE),
    Flag::long("runtime").takes(VALUE),
    Flag::long("storage-driver").takes(VALUE),
    Flag::long("tmpdir").takes(VALUE),
    Flag::long("url").takes(VALUE),
];
const PODMAN_GRAMMAR: Grammar = Grammar::new(Dialect::Posix, &[PODMAN_GLOBAL]);

/// `podman exec --help`. `-l`/`--latest` takes the place of the container.
const LATEST: Flag = Flag::pair("l", "latest");
const PODMAN_EXEC: &[Flag] = &[
    DETACH,
    Flag::long("detach-keys").takes(VALUE),
    Flag::pair("e", "env").takes(VALUE),
    Flag::long("env-file").takes(VALUE),
    Flag::pair("i", "interactive"),
    LATEST,
    Flag::long("preserve-fd").takes(VALUE),
    Flag::long("preserve-fds").takes(VALUE),
    Flag::long("privileged"),
    TTY,
    Flag::pair("u", "user").takes(VALUE),
    Flag::pair("w", "workdir").takes(VALUE),
];
const PODMAN_EXEC_GRAMMAR: Grammar = Grammar::new(Dialect::Posix, &[PODMAN_EXEC]);

/// `docker [global] exec …` or `docker [global] compose [global] exec …`.
fn docker_inner(args: &[String]) -> Option<&[String]> {
    let at = scan(args, &DOCKER_GRAMMAR)?.operand?;
    let rest = &args[at + 1..];
    match args[at].as_str() {
        "exec" => container_exec(rest, &DOCKER_EXEC_GRAMMAR, None),
        "compose" => {
            let sub = scan(rest, &COMPOSE_GRAMMAR)?.operand?;
            if rest[sub] != "exec" {
                return None;
            }
            container_exec(&rest[sub + 1..], &COMPOSE_EXEC_GRAMMAR, None)
        }
        _ => None,
    }
}

fn podman_inner(args: &[String]) -> Option<&[String]> {
    let at = scan(args, &PODMAN_GRAMMAR)?.operand?;
    if args[at] != "exec" {
        return None;
    }
    container_exec(&args[at + 1..], &PODMAN_EXEC_GRAMMAR, Some(&LATEST))
}

/// `[exec flags] CONTAINER CMD…`: the exec flags end at the container, as the
/// CLI reads them. With `latest`, there is no container operand.
fn container_exec<'a>(
    args: &'a [String],
    grammar: &Grammar,
    latest: Option<&Flag>,
) -> Option<&'a [String]> {
    let scan = scan(args, grammar)?;
    if scan.flags.iter().any(|t| t.is_one_of(SESSION_REFUSED)) {
        return None;
    }
    let at = scan.operand?;
    let no_container = latest.is_some_and(|flag| scan.flags.iter().any(|t| t.is(flag)));
    non_empty(&args[if no_container { at } else { at + 1 }..])
}

// --- kubectl / oc ------------------------------------------------------------

/// `kubectl options`. They are valid before and after the subcommand.
const KUBECTL_GLOBAL: &[Flag] = &[
    Flag::long("as").takes(VALUE),
    Flag::long("as-group").takes(VALUE),
    Flag::long("as-uid").takes(VALUE),
    Flag::long("cache-dir").takes(VALUE),
    Flag::long("certificate-authority").takes(VALUE),
    Flag::long("client-certificate").takes(VALUE),
    Flag::long("client-key").takes(VALUE),
    Flag::long("cluster").takes(VALUE),
    Flag::long("context").takes(VALUE),
    Flag::long("disable-compression"),
    Flag::long("insecure-skip-tls-verify"),
    Flag::long("kubeconfig").takes(VALUE),
    Flag::long("log-flush-frequency").takes(VALUE),
    Flag::long("match-server-version"),
    Flag::pair("n", "namespace").takes(VALUE),
    Flag::long("password").takes(VALUE),
    Flag::long("profile").takes(VALUE),
    Flag::long("profile-output").takes(VALUE),
    Flag::long("request-timeout").takes(VALUE),
    Flag::pair("s", "server").takes(VALUE),
    Flag::long("tls-server-name").takes(VALUE),
    Flag::long("token").takes(VALUE),
    Flag::long("user").takes(VALUE),
    Flag::long("username").takes(VALUE),
    Flag::pair("v", "v").takes(VALUE),
    Flag::long("vmodule").takes(VALUE),
    Flag::long("warnings-as-errors"),
];

/// `kubectl exec --help`. `oc exec` takes the same flags.
const KUBECTL_EXEC: &[Flag] = &[
    Flag::pair("c", "container").takes(VALUE),
    Flag::pair("f", "filename").takes(VALUE),
    Flag::long("pod-running-timeout").takes(VALUE),
    Flag::pair("q", "quiet"),
    Flag::pair("i", "stdin"),
    TTY,
];
const KUBECTL_EXEC_GRAMMAR: Grammar = Grammar::new(Dialect::Posix, &[KUBECTL_GLOBAL, KUBECTL_EXEC]);

/// `kubectl [flags] exec [flags] POD [flags] -- CMD…`. The `--` is required:
/// the form without it is deprecated and reads the command as flags.
fn kubectl_inner(args: &[String]) -> Option<&[String]> {
    let mut operands = Vec::new();
    for token in arg_tokenizer::tokenize_grammar(args, &KUBECTL_EXEC_GRAMMAR) {
        match token.kind {
            TokenKind::DashDash => {
                let [sub, _pod] = operands[..] else {
                    return None;
                };
                if args[sub] != "exec" {
                    return None;
                }
                return non_empty(&args[token.source_index + 1..]);
            }
            TokenKind::Positional if token.is_free_positional() => {
                operands.push(token.source_index);
            }
            TokenKind::Positional => {}
            TokenKind::Long | TokenKind::Short => {
                if token.flag().is_none() || token.is(&TTY) {
                    return None;
                }
            }
        }
    }
    None
}

// --- nix ---------------------------------------------------------------------

/// `-c`/`--command` of `nix shell` and `nix develop`: everything after it is
/// the command.
const NIX_COMMAND: Flag = Flag::pair("c", "command");

/// The value-taking options of `nix shell --help` and `nix develop --help`
/// (nix 2.36). Those taking two values (`--arg`, `--option`, …) are given
/// their first: the second reads as a positional, which is never `-c`.
const NIX_FLAGS: &[Flag] = &[
    Flag::long("arg").takes(VALUE),
    Flag::long("arg-from-file").takes(VALUE),
    Flag::long("arg-from-stdin").takes(VALUE),
    Flag::long("argstr").takes(VALUE),
    NIX_COMMAND,
    Flag::long("eval-store").takes(VALUE),
    Flag::long("expr").takes(VALUE),
    Flag::pair("f", "file").takes(VALUE),
    Flag::pair("I", "include").takes(VALUE),
    Flag::long("inputs-from").takes(VALUE),
    Flag::pair("k", "keep").takes(VALUE),
    Flag::long("log-format").takes(VALUE),
    Flag::long("option").takes(VALUE),
    Flag::long("output-lock-file").takes(VALUE),
    Flag::long("override-flake").takes(VALUE),
    Flag::long("override-input").takes(VALUE),
    Flag::long("phase").takes(VALUE),
    Flag::long("profile").takes(VALUE),
    Flag::long("redirect").takes(VALUE),
    Flag::long("reference-lock-file").takes(VALUE),
    Flag::long("store").takes(VALUE),
    Flag::pair("u", "unset").takes(VALUE),
    Flag::long("update-input").takes(VALUE),
];
const NIX_GRAMMAR: Grammar = Grammar::new(Dialect::Posix, &[NIX_FLAGS]);

/// `nix [flags] shell|develop [installables] [flags] -c CMD…`. `nix run`
/// has no `--command`: its `--` passes arguments to the installable's own
/// program, so it is not an exec boundary. Neither is `nix build`.
fn nix_inner(args: &[String]) -> Option<&[String]> {
    let tokens = arg_tokenizer::tokenize_grammar(args, &NIX_GRAMMAR);
    let mut subcommand = None;
    for (i, token) in tokens.iter().enumerate() {
        match token.kind {
            TokenKind::DashDash => return None,
            TokenKind::Positional if token.is_free_positional() && subcommand.is_none() => {
                let sub = args[token.source_index].as_str();
                if !matches!(sub, "shell" | "develop") {
                    return None;
                }
                subcommand = Some(sub);
            }
            TokenKind::Long | TokenKind::Short if token.is(&NIX_COMMAND) => {
                // `-c` must end its argument: in `-ci` nix reads `i` as the command.
                let ends_arg = tokens
                    .get(i + 1)
                    .is_none_or(|next| next.source_index != token.source_index);
                if subcommand.is_none() || token.attached.is_some() || !ends_arg {
                    return None;
                }
                return non_empty(&args[token.source_index + 1..]);
            }
            _ => {}
        }
    }
    None
}

// --- ssh ---------------------------------------------------------------------

/// `ssh` usage (OpenSSH 9): `-46AaCfGgKkMNnqsTtVvXxYy` and the value options.
/// Sessions with no remote stdout to filter are refused: `-f` (background),
/// `-N` (no command), `-t` (TTY), `-s` (subsystem), `-O` (control command),
/// `-W` (stdio forwarding), and the ones that print instead of connecting
/// (`-G`, `-Q`, `-V`).
const SSH_REFUSED: &[Flag] = &[
    Flag::short("f"),
    Flag::short("G"),
    Flag::short("N"),
    Flag::short("O").takes(VALUE),
    Flag::short("Q").takes(VALUE),
    Flag::short("s"),
    Flag::short("t"),
    Flag::short("V"),
    Flag::short("W").takes(VALUE),
];
const SSH_FLAGS: &[Flag] = &[
    Flag::short("4"),
    Flag::short("6"),
    Flag::short("A"),
    Flag::short("a"),
    Flag::short("B").takes(VALUE),
    Flag::short("b").takes(VALUE),
    Flag::short("C"),
    Flag::short("c").takes(VALUE),
    Flag::short("D").takes(VALUE),
    Flag::short("E").takes(VALUE),
    Flag::short("e").takes(VALUE),
    Flag::short("F").takes(VALUE),
    Flag::short("g"),
    Flag::short("I").takes(VALUE),
    Flag::short("i").takes(VALUE),
    Flag::short("J").takes(VALUE),
    Flag::short("K"),
    Flag::short("k"),
    Flag::short("L").takes(VALUE),
    Flag::short("l").takes(VALUE),
    Flag::short("M"),
    Flag::short("m").takes(VALUE),
    Flag::short("n"),
    Flag::short("o").takes(VALUE),
    Flag::short("P").takes(VALUE),
    Flag::short("p").takes(VALUE),
    Flag::short("q"),
    Flag::short("R").takes(VALUE),
    Flag::short("S").takes(VALUE),
    Flag::short("T"),
    Flag::short("v"),
    Flag::short("w").takes(VALUE),
    Flag::short("X"),
    Flag::short("x"),
    Flag::short("Y"),
    Flag::short("y"),
];
const SSH_GRAMMAR: Grammar = Grammar::new(Dialect::Posix, &[SSH_FLAGS, SSH_REFUSED]);

/// `ssh [flags] destination command…`. ssh joins the command words with
/// spaces and the remote login shell parses the result, so the words are read
/// the way that shell would read them ([`plain_words`]).
fn ssh_inner(args: &[String]) -> Option<Vec<String>> {
    let tokens = arg_tokenizer::tokenize_grammar(args, &SSH_GRAMMAR);
    let mut destination = None;
    for (i, token) in tokens.iter().enumerate() {
        match token.kind {
            TokenKind::DashDash => {
                destination = tokens.get(i + 1).map(|t| (t.source_index, i + 1));
                break;
            }
            TokenKind::Positional if token.is_free_positional() => {
                destination = Some((token.source_index, i));
                break;
            }
            TokenKind::Positional => {}
            TokenKind::Long => return None,
            TokenKind::Short => {
                if token.flag().is_none() || token.is_one_of(SSH_REFUSED) {
                    return None;
                }
            }
        }
    }
    let (host, host_token) = destination?;
    // ssh reads options again after the destination unless `--` ended them.
    if tokens
        .get(host_token + 1)
        .is_some_and(|t| t.kind != TokenKind::Positional)
    {
        return None;
    }
    plain_words(&args[host + 1..])
}

// --- ansible -----------------------------------------------------------------

const ANSIBLE_ARGS: Flag = Flag::pair("a", "args").takes(VALUE);
const ANSIBLE_MODULE: Flag = Flag::pair("m", "module-name").takes(VALUE);

/// Options that change what an ad-hoc run prints: `-o` folds each host to
/// one line, `-t` writes it to files, `-B` backgrounds it, `-C` skips the
/// command, and the list and syntax modes run nothing.
const ANSIBLE_REFUSED: &[Flag] = &[
    Flag::pair("B", "background").takes(VALUE),
    Flag::pair("C", "check"),
    Flag::long("list-hosts"),
    Flag::pair("o", "one-line"),
    Flag::long("syntax-check"),
    Flag::pair("t", "tree").takes(VALUE),
];

/// `ansible --help` (ansible-core 2.17).
const ANSIBLE_FLAGS: &[Flag] = &[
    ANSIBLE_ARGS,
    Flag::long("ask-vault-password"),
    Flag::pair("b", "become"),
    Flag::pair("K", "ask-become-pass"),
    Flag::long("become-method").takes(VALUE),
    Flag::long("become-user").takes(VALUE),
    Flag::pair("c", "connection").takes(VALUE),
    Flag::pair("D", "diff"),
    Flag::pair("e", "extra-vars").takes(VALUE),
    Flag::pair("f", "forks").takes(VALUE),
    Flag::pair("i", "inventory").takes(VALUE),
    Flag::pair("k", "ask-pass"),
    Flag::pair("l", "limit").takes(VALUE),
    ANSIBLE_MODULE,
    Flag::pair("M", "module-path").takes(VALUE),
    Flag::pair("P", "poll").takes(VALUE),
    Flag::long("playbook-dir").takes(VALUE),
    Flag::long("private-key").takes(VALUE),
    Flag::long("scp-extra-args").takes(VALUE),
    Flag::long("sftp-extra-args").takes(VALUE),
    Flag::long("ssh-common-args").takes(VALUE),
    Flag::long("ssh-extra-args").takes(VALUE),
    Flag::pair("T", "timeout").takes(VALUE),
    Flag::long("task-timeout").takes(VALUE),
    Flag::pair("u", "user").takes(VALUE),
    Flag::pair("v", "verbose"),
    Flag::long("vault-id").takes(VALUE),
    Flag::long("vault-password-file").takes(VALUE),
];
const ANSIBLE_GRAMMAR: Grammar = Grammar::new(Dialect::Posix, &[ANSIBLE_FLAGS, ANSIBLE_REFUSED]);

/// The modules whose `-a` is a command line: `command` (the default), `shell`
/// and `raw`.
const COMMAND_MODULES: &[&str] = &[
    "command",
    "shell",
    "raw",
    "ansible.builtin.command",
    "ansible.builtin.shell",
    "ansible.builtin.raw",
];

/// `ansible PATTERN [-m command|shell|raw] -a "CMD …"`. `command` splits the
/// string itself and the other two hand it to a shell, so it is read the way
/// a shell would read it ([`plain_words`]). A free-form parameter
/// (`chdir=/x find .`) is not a program name, and no filter matches it.
fn ansible_inner(args: &[String]) -> Option<Vec<String>> {
    let tokens = arg_tokenizer::tokenize_grammar(args, &ANSIBLE_GRAMMAR);
    let mut command = None;
    let mut module = None;
    for token in arg_tokenizer::before_dashdash(&tokens) {
        match token.kind {
            TokenKind::Long | TokenKind::Short => {
                if token.flag().is_none() || token.is_one_of(ANSIBLE_REFUSED) {
                    return None;
                }
                if token.is(&ANSIBLE_ARGS) {
                    command = token.value(&tokens);
                } else if token.is(&ANSIBLE_MODULE) {
                    module = token.value(&tokens);
                }
            }
            TokenKind::DashDash | TokenKind::Positional => {}
        }
    }
    if module.is_some_and(|m| !COMMAND_MODULES.contains(&m)) {
        return None;
    }
    plain_words(&[command?.to_string()])
}

// --- remote command strings ---------------------------------------------------

/// Characters that make a shell do more than split words: operators,
/// redirections, expansions, quoting, globs and comments.
const SHELL_SYNTAX: &[char] = &[
    ';', '&', '|', '<', '>', '(', ')', '$', '`', '\\', '"', '\'', '*', '?', '[', ']', '{', '}',
    '#', '!', '\n', '\r',
];

/// The argv a remote shell runs for `words` joined with spaces, when that
/// shell would only split them on whitespace. Anything else is refused.
fn plain_words(words: &[String]) -> Option<Vec<String>> {
    let line = words.join(" ");
    if line.contains(SHELL_SYNTAX) {
        return None;
    }
    let argv: Vec<String> = line.split_whitespace().map(str::to_string).collect();
    if argv.is_empty() { None } else { Some(argv) }
}

// --- ansible output ------------------------------------------------------------

/// Filters each host's block on its own, keeping the `host | STATUS |` header.
fn filter_ansible(filter: fn(&str) -> String, stdout: &str) -> String {
    let lines: Vec<&str> = stdout.lines().collect();
    let headers: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| is_host_header(line))
        .map(|(idx, _)| idx)
        .collect();
    let Some(&first) = headers.first() else {
        return filter(&strip_transport_noise(stdout));
    };
    let mut out: Vec<String> = lines[..first].iter().map(|l| (*l).to_string()).collect();
    for (n, &idx) in headers.iter().enumerate() {
        out.push(lines[idx].to_string());
        let end = headers.get(n + 1).copied().unwrap_or(lines.len());
        let body = strip_transport_noise(&lines[idx + 1..end].join("\n"));
        let filtered = filter(&body);
        let trimmed = filtered.trim_end();
        if !trimmed.is_empty() {
            out.push(trimmed.to_string());
        }
    }
    let mut rendered = out.join("\n");
    if stdout.ends_with('\n') {
        rendered.push('\n');
    }
    rendered
}

fn is_host_header(line: &str) -> bool {
    const MARKS: [&str; 4] = [
        " | CHANGED |",
        " | SUCCESS |",
        " | FAILED |",
        " | UNREACHABLE |",
    ];
    MARKS.iter().any(|mark| line.contains(mark))
}

/// `raw` and `shell` print the remote ssh's own stderr into each host's block.
fn strip_transport_noise(text: &str) -> String {
    let kept: Vec<&str> = text.lines().filter(|l| !is_transport_noise(l)).collect();
    let mut out = kept.join("\n");
    if text.ends_with('\n') && !out.is_empty() {
        out.push('\n');
    }
    out
}

fn is_transport_noise(line: &str) -> bool {
    let line = line.trim();
    line.starts_with("Warning: Permanently added")
        || line.starts_with("Shared connection to ")
        || (line.starts_with("Connection to ") && line.ends_with("closed."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::arg_tokenizer::assert_takes_value_table;

    fn words(cmd: &str) -> Vec<String> {
        cmd.split_whitespace().map(str::to_string).collect()
    }

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|p| (*p).to_string()).collect()
    }

    fn inner(cmd: &str) -> Option<String> {
        inner_command(&words(cmd)).map(|v| v.join(" "))
    }

    #[test]
    fn reads_the_inner_argv() {
        let cases = [
            ("docker exec -w /work box find /bin", "find /bin"),
            (
                "docker -H tcp://h:2375 exec -i -u root box find .",
                "find .",
            ),
            ("docker exec -e A=1 --env=B=2 box rg -n foo", "rg -n foo"),
            (
                "docker compose -f c.yml exec -T web grep -rn x .",
                "grep -rn x .",
            ),
            ("podman exec -i web find /bin", "find /bin"),
            ("podman exec -l find /bin", "find /bin"),
            ("kubectl -n demo exec pod -- find /bin", "find /bin"),
            (
                "kubectl exec -c app pod -n demo -- journalctl -n 5",
                "journalctl -n 5",
            ),
            (
                "oc --namespace demo exec pod -- grep -rn foo src",
                "grep -rn foo src",
            ),
            ("nix --offline shell nixpkgs#git -c find .", "find ."),
            ("nix develop .#ci --impure --command rg -n x", "rg -n x"),
            ("ssh -i /key -p 2222 box find /var", "find /var"),
            (
                "ssh -o BatchMode=yes -- box journalctl -n 80",
                "journalctl -n 80",
            ),
        ];
        for (cmd, expected) in cases {
            assert_eq!(inner(cmd).as_deref(), Some(expected), "{cmd}");
        }
    }

    #[test]
    fn reads_a_quoted_remote_string_as_words() {
        let ssh = argv(&["ssh", "box", "find /var -type f"]);
        assert_eq!(inner_command(&ssh), Some(words("find /var -type f")));
        let ansible = argv(&["ansible", "all", "-m", "raw", "-a", "find /bin -type f"]);
        assert_eq!(inner_command(&ansible), Some(words("find /bin -type f")));
        let default_module = argv(&["ansible", "web", "-a", "journalctl -n 20"]);
        assert_eq!(
            inner_command(&default_module),
            Some(words("journalctl -n 20"))
        );
    }

    #[test]
    fn fails_closed_on_what_it_cannot_attest() {
        let cmds = [
            // undeclared flag before the boundary
            "docker exec --not-a-flag box find .",
            "docker --mystery exec box find .",
            "kubectl exec --mystery pod -- find .",
            "ssh --mystery host find .",
            "ssh -Z host find .",
            // sessions with nothing to filter, or a terminal stream
            "docker exec -it box find .",
            "docker exec -d box find .",
            "docker compose exec -t web find .",
            "podman exec --tty web find .",
            "kubectl exec -ti pod -- find .",
            "ssh -t host find .",
            "ssh -N host",
            "ssh -f host find .",
            // ssh reads options again after the destination
            "ssh host -t find .",
            // no command, or no `--` for kubectl
            "ssh host",
            "docker exec box",
            "kubectl exec pod find /bin",
            "kubectl get pods -- find /bin",
            // not exec boundaries
            "docker run img find .",
            "nix build .",
            "nix run nixpkgs#findutils -- find .",
            "nix shell nixpkgs#git",
            "nix shell nixpkgs#git -ci find",
            "ansible all -m ping",
            "ansible all -m copy -a src=a",
            "ansible all -o -a uptime",
        ];
        for cmd in cmds {
            assert_eq!(inner(cmd), None, "{cmd}");
        }
    }

    #[test]
    fn refuses_remote_strings_a_shell_would_reinterpret() {
        for remote in [
            "find . | head",
            "find .; rm -rf x",
            "find $HOME",
            "find . -name '*.rs'",
            "find . -name *.rs",
            "grep -rn x . > out",
            "find `pwd`",
        ] {
            let ssh = argv(&["ssh", "host", remote]);
            assert_eq!(inner_command(&ssh), None, "{remote}");
            let ansible = argv(&["ansible", "all", "-a", remote]);
            assert_eq!(inner_command(&ansible), None, "{remote}");
        }
    }

    #[test]
    fn filters_only_commands_whose_raw_output_it_reads() {
        let filtered = [
            "docker exec box find /bin",
            "docker exec box fd rs",
            "kubectl exec pod -- grep -rn foo src",
            "ssh host rg -n foo",
        ];
        for cmd in filtered {
            assert!(boundary_filter(&words(cmd)).is_some(), "{cmd}");
        }
        let unfiltered = [
            // filters that do not read the default output of these
            "docker exec box git log -n 20",
            "docker exec box git diff",
            "docker exec box ls -la",
            // `rtk log` summarizes and cuts lines without a recall hint
            "ssh host journalctl -n 400",
            // flags that change the output's shape
            "docker exec box find . -printf %p",
            "docker exec box find . -exec cat {} +",
            "docker exec box grep -c foo file",
            "docker exec box rg --json foo",
            "docker exec box grep -l foo -r .",
        ];
        for cmd in unfiltered {
            assert!(boundary_filter(&words(cmd)).is_none(), "{cmd}");
        }
    }

    #[test]
    fn filters_find_stdout() {
        let argv = words("ssh box find /bin");
        let raw = "/bin/a\n/bin/b\n/bin/c\n";
        let out = apply(&argv, raw).expect("find filter");
        assert!(out.starts_with("3 files in 1 dirs"), "{out}");
    }

    #[test]
    fn filters_each_ansible_host() {
        let argv = argv(&["ansible", "all", "-m", "raw", "-a", "find /bin"]);
        let raw = "\
localhost | CHANGED | rc=0 >>
/bin/a
/bin/b
web1 | CHANGED | rc=0 >>
/usr/bin/a
Shared connection to 10.0.0.5 closed.
";
        let out = apply(&argv, raw).expect("ansible filter");
        assert!(out.contains("localhost | CHANGED |"), "{out}");
        assert!(out.contains("web1 | CHANGED |"), "{out}");
        assert!(!out.contains("Shared connection"), "{out}");
        assert_eq!(out.matches("files in").count(), 2, "{out}");
    }

    #[test]
    fn find_output_shrinks_by_at_least_a_fifth() {
        // 20 dirs of 10 files: under both caps, so nothing is truncated.
        let raw: String = (0..200)
            .map(|i| format!("/srv/app/node_modules/pkg{}/lib/file{}.js\n", i % 20, i))
            .collect();
        let out = apply(&words("docker exec box find /srv/app"), &raw).expect("find filter");
        let savings = 100.0 - out.len() as f64 / raw.len() as f64 * 100.0;
        assert!(savings >= 20.0, "expected >=20% savings, got {savings:.1}%");
    }

    #[test]
    fn rewrite_rules_reach_the_runner() {
        for cmd in [
            "docker exec box find /bin",
            "docker compose exec web find .",
            "kubectl exec pod -- find /bin",
            "oc exec pod -- find /bin",
            "podman exec web find /bin",
            "nix shell nixpkgs#findutils -c find .",
            "nix --offline develop --command rg -n x",
            "ansible all -m raw -a \"find /bin\"",
        ] {
            let rewritten =
                crate::discover::registry::rewrite_command(cmd, &[], &[]).unwrap_or_default();
            assert!(rewritten.starts_with("rtk "), "{cmd} -> {rewritten}");
        }
        assert_eq!(
            crate::discover::registry::rewrite_command("oc exec pod -- find /bin", &[], &[]),
            Some("rtk oc exec pod -- find /bin".to_string())
        );
        // The outer command matches a rule, but the runner would only pass it through.
        for cmd in [
            "nix build .",
            "nix run . -- find .",
            "nix shell nixpkgs#cargo -c cargo build",
            "kubectl exec pod -- cargo test",
            "kubectl exec -it pod -- find /bin",
            "docker compose exec web bash",
            "podman exec -t web find /bin",
            "ansible all -m ping",
            "ansible all -a uptime",
        ] {
            assert_eq!(
                crate::discover::registry::rewrite_command(cmd, &[], &[]),
                None,
                "{cmd}"
            );
        }
    }

    #[test]
    fn grammars_match_their_tables() {
        let v = Some(VALUE);
        assert_takes_value_table(
            &DOCKER_EXEC_GRAMMAR,
            &[
                (TokenKind::Short, &["e", "u", "w"], v),
                (
                    TokenKind::Long,
                    &["detach-keys", "env", "env-file", "user", "workdir"],
                    v,
                ),
                (TokenKind::Short, &["d", "i", "t"], None),
                (
                    TokenKind::Long,
                    &["detach", "interactive", "privileged", "tty"],
                    None,
                ),
            ],
        );
        assert_takes_value_table(
            &SSH_GRAMMAR,
            &[
                (
                    TokenKind::Short,
                    &[
                        "B", "b", "c", "D", "E", "e", "F", "I", "i", "J", "L", "l", "m", "O", "o",
                        "P", "p", "Q", "R", "S", "W", "w",
                    ],
                    v,
                ),
                (
                    TokenKind::Short,
                    &[
                        "4", "6", "A", "a", "C", "f", "G", "g", "K", "k", "M", "N", "n", "q", "s",
                        "T", "t", "V", "v", "X", "x", "Y", "y",
                    ],
                    None,
                ),
            ],
        );
    }
}
