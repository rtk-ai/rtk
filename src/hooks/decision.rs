//! The single place RTK decides what a hook should do with a command.
//!
//! Three entry points ask the same question — may this command be rewritten,
//! and may the rewrite be auto-allowed?
//!
//! | Entry point | Verdict source | Identity rewrite |
//! |---|---|---|
//! | `rtk hook <agent>` (`hook_cmd`) | `check_command_for(cmd, host)` | suppressed |
//! | `rtk rewrite` (`rewrite_cmd`, run as a subprocess by the shell/TS/Python delegates) | Claude Code's rules | reported |
//! | `rtk hook check` (`main.rs`) | whatever the named `--agent` consults, via [`AgentPath`] | suppressed |
//!
//! Each also hands [`decide`] a [`DenyRules`], which is not the verdict but a
//! statement about the *caller*: whether it is the one path whose deny rules
//! RTK reads and whose hook asks explicitly for every wrap it builds. That
//! is what decides whether a fish script may be wrapped, because once a
//! script reaches a fish the verdict no longer describes what runs. Only
//! `rtk hook claude` qualifies — see
//! [`ClaudeHookPermissions`](super::permissions::ClaudeHookPermissions).
//!
//! [`decide`] is the shared answer. What legitimately differs between callers
//! stays outside it: the verdict is passed in rather than looked up, so each
//! host consults its own permission rules and tests stay independent of the
//! machine's settings (#3146); the no-op-rewrite policy lives in
//! [`decide_for_agent`], which every hook shares and the CLI does not; and
//! whether the caller runs its own approval gate on the result lives in
//! [`ApprovalOwner`], which only ever relaxes the *default* ask, and never on
//! a fish wrap.

use super::permissions::{DenyRules, Host, PermissionVerdict};
use crate::core::user_env;
use crate::discover::registry::rewrite_command;

/// What a hook should do with a command.
///
/// `rewrite_cmd` renders these as the exit codes its delegates branch on
/// (`AllowRewrite` → 0, `AskRewrite` → 3, `Deny` → 2, `Defer` → 1); the
/// in-process hosts render them as their own JSON response shapes.
#[derive(Debug, PartialEq)]
pub(crate) enum HookDecision {
    /// Rewrite, and the host may auto-allow it — an explicit user allow rule matched.
    AllowRewrite(String),
    /// Rewrite, without an allow from RTK; [`AskOwner`] says whether the host's
    /// own permission check decides or the hook asks itself.
    AskRewrite(String, AskOwner),
    /// Say nothing; let the host handle the command untouched.
    Defer,
    /// A deny rule matched — stay out of the way of the host's native deny.
    Deny,
}

/// Whether an [`HookDecision::AskRewrite`] may be left to the host's own
/// permission rules, or the hook has to ask itself.
///
/// Each host renders an ask its own way. Only the Claude hook's path can be
/// handed a [`AskOwner::Hook`] ask today (`rtk hook check --agent claude`
/// prints it like any rewrite), and `rtk hook claude` is the host response that
/// tells the two apart: no `permissionDecision` for [`AskOwner::Host`], `"ask"`
/// for [`AskOwner::Hook`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AskOwner {
    /// The host's rules may judge the rewritten command as they would any
    /// other: it says what runs.
    Host,
    /// The rewritten command hides its parts from the host's rules (the fish
    /// wrap is one `rtk run` command), so no rule of the host may allow it
    /// unprompted, no delegate relaxes it, and a rewrite that changed nothing
    /// keeps its ask.
    Hook,
}

/// The environment variable a delegate sets to say which agent it speaks for.
///
/// Deliberately not a CLI flag. `Commands::Rewrite`'s positional is
/// `trailing_var_arg = true, allow_hyphen_values = true`, so an rtk that does
/// not know a flag folds it into the command text it is asked to judge — and
/// the permission gate then sees `--host openclaw git push` where the user
/// wrote `git push`, which no `Bash(git push *)` deny rule matches. A delegate
/// ships independently of the binary, so that skew is the normal case during
/// an upgrade, not an edge one. An rtk that does not know this variable
/// ignores it and keeps its current behaviour, which is the only arrangement
/// where old and new cannot disagree about a deny.
/// `the_host_is_not_an_argv_token_so_versions_cannot_disagree` in
/// `tests/hook_decision_protocol_test.rs` pins both halves.
pub(crate) const REWRITE_HOST_ENV: &str = "RTK_REWRITE_HOST";

/// Who decides whether the rewritten command may actually run.
///
/// `rtk rewrite` reports a decision through an exit code, and delegates read
/// that code in one of two ways. Most treat it as the permission decision
/// itself. OpenClaw does not: it applies `tools.exec.mode`, `security` and
/// `ask` to whatever the `before_tool_call` hook hands back, so an `Ask` from
/// RTK becomes a *second* prompt, sourced from Claude Code's settings files,
/// on a runtime that never opted into them (#3908).
///
/// This only ever relaxes the *default* ask. It is applied by
/// [`ApprovalOwner::apply`], which matches on a [`HookDecision::AskRewrite`]
/// carrying [`PermissionVerdict::Default`] alone. A `Default` verdict means no
/// rule matched, so RTK is imposing another agent's settings on a runtime that
/// never opted into them — that is the prompt #3908 is about. An explicit
/// [`PermissionVerdict::Ask`] is the user's own instruction and is left for the
/// host to honour, and a [`HookDecision::Deny`] and a [`HookDecision::Defer`]
/// are structurally out of reach — a host name cannot turn a denied command
/// into an allowed rewrite, nor discard an explicit ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApprovalOwner {
    /// RTK's exit code is the permission decision. The default, and what every
    /// delegate but OpenClaw wants.
    Rtk,
    /// The delegate gates the rewritten command itself, so RTK asking too
    /// would be the second gate. Its deny gate still applies.
    Delegate,
}

impl ApprovalOwner {
    /// Read [`REWRITE_HOST_ENV`], resolving the name through [`AgentPath`] so
    /// there is one list of agent names rather than a second one here.
    ///
    /// Fails closed. An unknown name, a differently-cased one, an agent that
    /// does not reach RTK through `rtk rewrite` at all, or no variable set
    /// gives [`ApprovalOwner::Rtk`] — the stricter behaviour, and today's. A
    /// typo must never borrow another host's rules or drop a gate, which is
    /// what an unknown-value fallback to a *named* host would do.
    pub(crate) fn from_env() -> Self {
        match user_env::var(REWRITE_HOST_ENV) {
            Some(name) => match AgentPath::lookup(&name) {
                Some(AgentPath::ViaRewrite(owner)) => owner,
                _ => Self::Rtk,
            },
            None => Self::Rtk,
        }
    }

    /// Relax the default ask into an allow when the delegate owns approval.
    ///
    /// Only a [`PermissionVerdict::Default`] verdict relaxes: it means no rule
    /// matched, so RTK is imposing another agent's settings on a runtime that
    /// never opted into them (#3908). An explicit [`PermissionVerdict::Ask`] is
    /// the user's own instruction and is left for the host to honour; every
    /// other decision passes through by construction.
    ///
    /// Only an ask the host owns relaxes. An [`AskOwner::Hook`] ask is never
    /// promoted, though none reaches a delegate today: the delegate paths are
    /// [`DenyRules::Unattested`], so they never wrap.
    pub(crate) fn apply(self, decision: HookDecision, verdict: PermissionVerdict) -> HookDecision {
        match (self, verdict, decision) {
            (
                Self::Delegate,
                PermissionVerdict::Default,
                HookDecision::AskRewrite(rewritten, AskOwner::Host),
            ) => HookDecision::AllowRewrite(rewritten),
            (_, _, other) => other,
        }
    }
}

/// Decide what to do with `cmd`, given a permission verdict for it.
///
/// The gate order is load-bearing:
///
/// 1. **Deny wins outright.** Checked before anything else so a denied command
///    is never even considered for rewriting. A [`PermissionVerdict::Defer`]
///    yields `Defer` instead: no rewrite, no decision.
/// 2. **A provably-fish script is wrapped, where no deny rule can be in play.**
///    A host that evaluates the command string with a POSIX layer fails to
///    parse it before RTK is consulted at all, so it is handed back as
///    `rtk run --shell fish -c '<script>'` — with its own commands rewritten
///    first, so wrapping costs no savings. The wrap refuses everything gate 3
///    refuses, and is offered only when [`DenyRules`] says RTK reads this
///    host's deny rules and it has none: past this point the script is read by
///    a fish, where gate 1's segmenter no longer describes what runs.
///    Off unless `hooks.wrap_fish_scripts` turns it on; `src/hooks/README.md` records
///    why it runs ahead of gate 3.
/// 3. **Unattestable constructs are refused.** Command substitution and
///    file-target redirects can't be decomposed into segments the permission
///    gate can check individually, so a rewrite could smuggle an unchecked
///    command past an allow rule. `check_command_with_rules` already forces
///    such a command to `Ask`; refusing to rewrite it at all is the stronger
///    guarantee. Heredocs reach the same outcome, though most of them stop at
///    this gate only because a `<<` operand reads as a file target; what
///    actually refuses them is `rewrite_command`'s own `has_heredoc`, which
///    catches the forms this gate lets past (see #3980).
/// 4. **Otherwise rewrite if a rule matches**, and auto-allow only on an
///    explicit `Allow`. Every other verdict — including `Default`, where no
///    rule matched at all — yields `AskRewrite`. `Default` must never reach
///    `AllowRewrite`: that would auto-approve every rewritable command on a
///    machine with no permission rules configured (#1155).
///
/// An identity rewrite (`cmd` was already RTK-prefixed) is reported here as a
/// normal rewrite. Callers that want it suppressed apply [`suppress_identity`].
pub(crate) fn decide(cmd: &str, verdict: PermissionVerdict, deny_rules: DenyRules) -> HookDecision {
    let (excluded, transparent_prefixes) = crate::core::config::hook_rewrite_params();
    decide_with_params(cmd, verdict, &excluded, &transparent_prefixes, deny_rules)
}

/// [`decide`] with the rewrite parameters supplied by the caller, mirroring
/// [`check_command_with_rules_and_prefixes`](super::permissions::check_command_with_rules_and_prefixes).
///
/// `hook_rewrite_params` reads `config.toml`, which in a test build is the
/// calling test's own. Taking the parameters lets a test state the
/// `exclude_commands` and `transparent_prefixes` it means instead of writing a
/// file for them, the same way the verdict is passed in rather than looked up
/// (#3146).
pub(crate) fn decide_with_params(
    cmd: &str,
    verdict: PermissionVerdict,
    excluded: &[String],
    transparent_prefixes: &[String],
    deny_rules: DenyRules,
) -> HookDecision {
    decide_with_wrap(
        cmd,
        verdict,
        excluded,
        transparent_prefixes,
        deny_rules,
        crate::discover::fish_script::try_wrap,
    )
}

/// [`decide_with_params`] with the fish-script wrapper injected, so a test pins
/// the wrap outcome instead of depending on the machine's `fish` binary and
/// `hooks.wrap_fish_scripts` — the same reason the verdict and the rewrite
/// parameters are passed in rather than looked up.
pub(crate) fn decide_with_wrap(
    cmd: &str,
    verdict: PermissionVerdict,
    excluded: &[String],
    transparent_prefixes: &[String],
    deny_rules: DenyRules,
    wrap_fish: fn(&str) -> Option<String>,
) -> HookDecision {
    decide_with_attestation(
        cmd,
        verdict,
        excluded,
        transparent_prefixes,
        deny_rules.permit_wrap().then_some(|| deny_rules),
        wrap_fish,
    )
}

/// `None` keeps callers without wrap authority out of the wrapper entirely.
/// A Claude settings snapshot is attested only after the wrapper's pure gates
/// and environment probes succeed.
fn decide_with_attestation(
    cmd: &str,
    verdict: PermissionVerdict,
    excluded: &[String],
    transparent_prefixes: &[String],
    attest: Option<impl FnOnce() -> DenyRules>,
    wrap_fish: fn(&str) -> Option<String>,
) -> HookDecision {
    if verdict == PermissionVerdict::Deny {
        return HookDecision::Deny;
    }

    if verdict == PermissionVerdict::Defer {
        return HookDecision::Defer;
    }

    // A provably-fish script fails to parse in a POSIX host layer before RTK is
    // ever consulted, so it is handed back as one quoted argument every layer
    // can parse. Its own commands are rewritten first — the wrap would
    // otherwise cost every saving the rewrite rules deliver for the script's
    // leading command. Never auto-allowed: the script's content is not
    // attested, so its strongest verdict is `Ask` even under an allow rule,
    // and the Claude hook says so explicitly rather than leaving the decision
    // to the host (`hook_cmd::process_claude_payload_from_decision`).
    //
    // Offered only where there is provably no deny rule for the script to
    // escape. Once the script reaches a fish, RTK's segmenters no longer
    // describe what runs — fish starts a command where bash has no grammar at
    // all, and resolves words at run time — so the question is answered about
    // the *host* rather than about the script: this host's deny rules are ones
    // RTK reads, and there are none. Every other case defers, which is what
    // the command did before the wrap existed. See [`DenyRules`].
    if let Some(attest) = attest
        && wrap_fish(cmd).is_some()
        && attest().permit_wrap()
    {
        let rewritten = rewrite_command(cmd, excluded, transparent_prefixes);
        let script = rewritten.as_deref().unwrap_or(cmd);
        return HookDecision::AskRewrite(
            crate::discover::fish_script::wrap(script),
            AskOwner::Hook,
        );
    }

    if crate::discover::lexer::contains_unattestable_construct(cmd) {
        return HookDecision::Defer;
    }

    match rewrite_command(cmd, excluded, transparent_prefixes) {
        Some(rewritten) if verdict == PermissionVerdict::Allow => {
            HookDecision::AllowRewrite(rewritten)
        }
        Some(rewritten) => HookDecision::AskRewrite(rewritten, AskOwner::Host),
        None => HookDecision::Defer,
    }
}

/// [`decide`], plus the no-op suppression every agent applies.
///
/// This is the composition every *hook* wants, as opposed to [`decide`] alone,
/// which is what the `rtk rewrite` CLI renders. Every hook entry point goes
/// through here so they cannot drift apart.
pub(crate) fn decide_for_agent(
    cmd: &str,
    verdict: PermissionVerdict,
    deny_rules: DenyRules,
) -> HookDecision {
    decide_for_agent_at(cmd, verdict, deny_rules, None)
}

/// [`decide_for_agent`] for a hook whose payload reports the command's working
/// directory: inside a Claude Code managed worktree, `git` is left unrewritten.
///
/// Claude Code's worktree-isolation guard runs on the command *after* the hook
/// has rewritten it, and it only accepts git spelled plainly (or under the few
/// launchers it models). A rewritten `rtk git …` is refused outright as
/// "cannot be shown not to be git", so no git command could run from an
/// isolated session (#3864). The payload carries no isolation flag, so this
/// checks `<repo>/.claude/worktrees/<name>` (see [`in_claude_worktree`]) as a
/// zero-I/O fast path. [`decide_for_claude_hook_at`] additionally checks the
/// session transcript for the latest `worktree-state` record when a command
/// mentions `git` (see [`transcript_in_worktree`]), covering worktrees placed
/// outside `.claude/worktrees/` (#4634); if the transcript is missing,
/// unreadable, malformed, or lacks a record within the scan cap, it falls back
/// silently to `false`. The rest of a chain is still rewritten:
/// `git status && cargo build` → `git status && rtk cargo build`.
pub(crate) fn decide_for_agent_at(
    cmd: &str,
    verdict: PermissionVerdict,
    deny_rules: DenyRules,
    cwd: Option<&str>,
) -> HookDecision {
    decide_for_agent_at_with_attestation(
        cmd,
        verdict,
        deny_rules.permit_wrap().then_some(|| deny_rules),
        cwd.is_some_and(in_claude_worktree),
    )
}

/// The real Claude hook and its diagnostic share the same permission snapshot.
pub(crate) fn decide_for_claude_hook_at(
    cmd: &str,
    permissions: &super::permissions::ClaudeHookPermissions,
    cwd: Option<&str>,
    transcript_path: Option<&str>,
) -> HookDecision {
    let in_worktree = cwd.is_some_and(in_claude_worktree)
        || (cmd_mentions_git(cmd) && transcript_path.is_some_and(transcript_in_worktree));
    decide_for_agent_at_with_attestation(
        cmd,
        permissions.verdict,
        Some(|| permissions.deny_rules()),
        in_worktree,
    )
}

fn decide_for_agent_at_with_attestation(
    cmd: &str,
    verdict: PermissionVerdict,
    attest: Option<impl FnOnce() -> DenyRules>,
    in_worktree: bool,
) -> HookDecision {
    let (mut excluded, transparent_prefixes) = crate::core::config::hook_rewrite_params();
    if in_worktree {
        excluded.push("git".to_string());
    }
    suppress_identity(
        cmd,
        decide_with_attestation(
            cmd,
            verdict,
            &excluded,
            &transparent_prefixes,
            attest,
            crate::discover::fish_script::try_wrap,
        ),
    )
}

/// Whether `cwd` is inside a worktree Claude Code manages
/// (`<repo>/.claude/worktrees/<name>`, or deeper).
pub(crate) fn in_claude_worktree(cwd: &str) -> bool {
    let parts: Vec<&str> = std::path::Path::new(cwd)
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect();
    parts
        .windows(3)
        .any(|w| w[0] == super::constants::CLAUDE_DIR && w[1] == "worktrees")
}

const WORKTREE_SCAN_CHUNK: usize = 64 * 1024;
const WORKTREE_SCAN_CAP: u64 = 32 * 1024 * 1024;
const WORKTREE_LINE_CAP: usize = 1024 * 1024;
const WORKTREE_MARKER: &[u8] = b"worktree-state";

fn cmd_mentions_git(cmd: &str) -> bool {
    cmd.as_bytes()
        .windows(3)
        .any(|w| w.eq_ignore_ascii_case(b"git"))
}

/// Whether the Claude Code session transcript records an active worktree
/// isolation (`type == "worktree-state"` with an object `worktreeSession`).
///
/// Scans backwards from EOF in 64 KiB chunks up to 32 MiB so a `claude -w`
/// entry written at session start is still found past a large tail, and stops
/// at the first valid `worktree-state` record so an `ExitWorktree` (`null`)
/// hides earlier entries. Lines larger than 1 MiB are skipped without dropping
/// neighboring lines. Any I/O error, non-regular file, or malformed line
/// returns `false` silently — hooks must never block or print to stderr.
pub(crate) fn transcript_in_worktree(path: &str) -> bool {
    transcript_in_worktree_with_limits(
        path,
        WORKTREE_SCAN_CHUNK,
        WORKTREE_SCAN_CAP,
        WORKTREE_LINE_CAP,
    )
}

fn transcript_in_worktree_with_limits(
    path: &str,
    chunk_size: usize,
    scan_cap: u64,
    line_cap: usize,
) -> bool {
    use std::io::{Read, Seek, SeekFrom};

    if path.is_empty() || chunk_size == 0 {
        return false;
    }
    // Check before open so a FIFO or device cannot block inside File::open.
    if !std::fs::metadata(path).is_ok_and(|meta| meta.is_file()) {
        return false;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let len = meta.len();
    if len == 0 {
        return false;
    }

    let floor = len.saturating_sub(scan_cap);
    let mut offset = len;
    let mut buf = vec![0u8; (chunk_size as u64).min(len) as usize];
    let mut carry_rev: Vec<u8> = Vec::new();
    let mut skip_line = false;

    while offset > floor {
        let to_read = (offset - floor).min(buf.len() as u64) as usize;
        offset -= to_read as u64;
        if file.seek(SeekFrom::Start(offset)).is_err() {
            return false;
        }
        let chunk = &mut buf[..to_read];
        if file.read_exact(chunk).is_err() {
            return false;
        }

        let mut end = chunk.len();
        while let Some(nl) = chunk[..end].iter().rposition(|&b| b == b'\n') {
            if let Some(state) = finish_line(
                &chunk[nl + 1..end],
                &mut carry_rev,
                &mut skip_line,
                line_cap,
            ) {
                return state;
            }
            end = nl;
        }

        let remainder = &chunk[..end];
        if offset == 0 {
            if let Some(state) = finish_line(remainder, &mut carry_rev, &mut skip_line, line_cap) {
                return state;
            }
        } else if !skip_line {
            if carry_rev.len().saturating_add(remainder.len()) > line_cap {
                carry_rev.clear();
                skip_line = true;
            } else {
                carry_rev.extend(remainder.iter().rev());
            }
        }
    }

    false
}

fn finish_line(
    prefix: &[u8],
    carry_rev: &mut Vec<u8>,
    skip_line: &mut bool,
    line_cap: usize,
) -> Option<bool> {
    if *skip_line {
        *skip_line = false;
        carry_rev.clear();
        return None;
    }
    if carry_rev.is_empty() {
        return parse_worktree_state(prefix);
    }
    let result = if carry_rev.len().saturating_add(prefix.len()) <= line_cap {
        carry_rev.extend(prefix.iter().rev());
        carry_rev.reverse();
        parse_worktree_state(carry_rev)
    } else {
        None
    };
    carry_rev.clear();
    result
}

fn parse_worktree_state(line: &[u8]) -> Option<bool> {
    if !line
        .windows(WORKTREE_MARKER.len())
        .any(|w| w == WORKTREE_MARKER)
    {
        return None;
    }
    let entry: serde_json::Value = serde_json::from_slice(line).ok()?;
    if entry.get("type").and_then(serde_json::Value::as_str) != Some("worktree-state") {
        return None;
    }
    match entry.get("worktreeSession") {
        Some(serde_json::Value::Object(_)) => Some(true),
        Some(serde_json::Value::Null) => Some(false),
        _ => None,
    }
}

/// Turn a rewrite that changed nothing into a [`HookDecision::Defer`].
///
/// A command that is already RTK-prefixed rewrites to itself, and a hook that
/// reports that is asking its host to apply an edit with no effect. What that
/// costs is per host: Copilot IDE renders a rewrite as a deny-with-suggestion,
/// so it refuses the command and tells the user to re-run the very thing they
/// ran; Cursor raises a permission prompt for it. The plugins that shell out to
/// `rtk rewrite` reach the same outcome in their own code --
/// `hooks/pi/rtk.ts` (shared with omp), `hooks/hermes/rtk-rewrite/__init__.py`
/// and `openclaw/index.ts` all gate on `rewritten != command`.
/// `hooks/opencode/rtk.ts` shells out to `rtk hook opencode` instead, which
/// goes through here in-process and answers `{}` for the no-op.
///
/// `Defer` is not uniformly neutral, though: Gemini renders it as `ask_user`,
/// so there suppression trades a no-op rewrite for a confirmation prompt even
/// when that host's own allow rule covers the command.
///
/// The comparison is byte-exact while `rewrite_command` returns a trimmed,
/// continuation-collapsed string, so a command differing only in leading or
/// trailing whitespace is not suppressed.
///
/// `rtk rewrite` itself reports the no-op as a normal rewrite, exit 0 or 3 with
/// the command unchanged on stdout. It answers "what is the RTK form of this
/// command", and for an already-prefixed one that form is itself; whether that
/// counts as a change is the caller's question, which is why those plugins
/// compare. `decision_consistency` in `tests/hook_decision_protocol_test.rs`
/// pins the difference.
pub(crate) fn suppress_identity(cmd: &str, decision: HookDecision) -> HookDecision {
    match decision {
        HookDecision::AllowRewrite(ref rewritten)
        | HookDecision::AskRewrite(ref rewritten, AskOwner::Host)
            if rewritten == cmd =>
        {
            HookDecision::Defer
        }
        other => other,
    }
}

/// How the hook RTK installs for a given `--agent` actually reaches a decision.
///
/// `rtk init` supports more agents than [`Host`] has variants, because they
/// differ in *whose* permission rules their hook consults — not all of them
/// consult any. A diagnostic that ignores that reports the wrong hook's answer.
///
/// They do not differ on a rewrite that changed nothing: every agent discards
/// it. The in-process hosts do so in `hook_cmd`; the ones that shell out to
/// `rtk rewrite` do so in their own plugin, because `rtk rewrite` reports the
/// no-op rather than suppressing it (see [`suppress_identity`]).
pub(crate) enum AgentPath {
    /// `rtk hook claude` — the one host whose rules RTK reads and whose hook
    /// asks explicitly for every wrap it builds, which is what the fish wrap needs
    /// (`permissions::ClaudeHookPermissions`). Copilot reads the same
    /// settings but judges the returned command itself, so it is
    /// [`AgentPath::InProcess`] like every other host.
    ClaudeHook,
    /// `rtk hook <agent>` — decides in this process, against the host's own
    /// permission rules.
    InProcess(Host),
    /// A plugin or shell script that shells out to `rtk rewrite`. Every one of
    /// them is judged against Claude Code's rules, because that entry point has
    /// no rule source of its own — including the deny rules, which is what
    /// keeps an explicit deny enforced for all of them.
    ///
    /// They differ only in what they do with the answer, which is what the
    /// [`ApprovalOwner`] records: a delegate that gates the rewritten command
    /// itself does not want RTK to ask as well for a command no rule matched.
    ViaRewrite(ApprovalOwner),
    /// A rules-file install — RTK ships instructions telling the agent to
    /// prefix commands itself. There is no hook and no permission surface, so
    /// only the rewrite rules apply.
    RulesOnly,
}

impl AgentPath {
    /// The path for an `--agent` value, reporting the accepted values on stderr
    /// when there is no such install target.
    ///
    /// Every [`crate::AgentTarget`] must resolve, plus the targets installed by
    /// a flag rather than an enum variant — `rtk init --copilot`, `--gemini`,
    /// `--codex`, `--opencode`, and OpenClaw's own installer — pinned by
    /// `agent_path_covers_every_install_target`.
    // Reached only from `rtk hook check`, never from a hook's own stream.
    #[allow(clippy::print_stderr)]
    pub(crate) fn from_agent(agent: &str) -> Option<Self> {
        let path = Self::lookup(agent);
        if path.is_none() {
            eprintln!(
                "Unknown agent: {} (expected one of: {})",
                agent,
                Self::AGENTS.join(", ")
            );
        }
        path
    }

    /// The mapping itself, so tests can exercise it without writing to stderr.
    fn lookup(agent: &str) -> Option<Self> {
        match agent {
            // `copilot` reads Claude Code's settings rather than a Copilot file
            // (see `hook_cmd`'s `vscode_response` and `copilot_cli_response`).
            "antigravity" => Some(Self::InProcess(Host::Antigravity)),
            "cline" | "kilocode" | "kimi" | "windsurf" => Some(Self::RulesOnly),
            "claude" => Some(Self::ClaudeHook),
            "copilot" => Some(Self::InProcess(Host::Claude)),
            "codex" => Some(Self::InProcess(Host::Codex)),
            "trae" => Some(Self::InProcess(Host::Trae)),
            "cursor" => Some(Self::InProcess(Host::Cursor)),
            "droid" => Some(Self::InProcess(Host::Droid)),
            "gemini" => Some(Self::InProcess(Host::Gemini)),
            // OpenClaw applies its own exec policy to whatever the
            // `before_tool_call` hook returns, so RTK asking as well is a
            // second gate on a runtime that never opted into Claude Code's
            // settings (#3908). Its deny gate is unaffected -- see
            // `ApprovalOwner`.
            "openclaw" => Some(Self::ViaRewrite(ApprovalOwner::Delegate)),
            "opencode" => Some(Self::InProcess(Host::OpenCode)),
            "hermes" | "omp" | "pi" => Some(Self::ViaRewrite(ApprovalOwner::Rtk)),
            "vibe" => Some(Self::InProcess(Host::Vibe)),
            _ => None,
        }
    }

    /// The `--agent` values [`AgentPath::lookup`] accepts.
    const AGENTS: &'static [&'static str] = &[
        "antigravity",
        "claude",
        "cline",
        "codex",
        "copilot",
        "cursor",
        "droid",
        "gemini",
        "hermes",
        "kilocode",
        "kimi",
        "omp",
        "openclaw",
        "opencode",
        "pi",
        "trae",
        "vibe",
        "windsurf",
    ];

    /// The verdict this agent's hook judges `cmd` against.
    ///
    /// Through [`check_command_for`](super::permissions::check_command_for),
    /// not the rule triple, because a host can have a rule source that is not
    /// Claude-shaped — OpenCode's lives in `permissions_opencode` — and this
    /// diagnostic must report the denial its hook reports.
    fn verdict(&self, cmd: &str) -> PermissionVerdict {
        match self {
            Self::ClaudeHook => super::permissions::check_command_for(cmd, Host::Claude),
            Self::InProcess(host) => super::permissions::check_command_for(cmd, *host),
            // `rtk rewrite` always reads Claude Code's rules, for every
            // delegate. Naming a host changes what is done with the verdict,
            // never where the verdict comes from.
            Self::ViaRewrite(_) => super::permissions::check_command_for(cmd, Host::Claude),
            // No hook, so no rules to consult.
            Self::RulesOnly => PermissionVerdict::Default,
        }
    }

    /// Who owns approval for this agent — [`ApprovalOwner::Rtk`] for every
    /// path but a delegate that gates the rewritten command itself.
    fn approval_owner(&self) -> ApprovalOwner {
        match self {
            Self::ViaRewrite(owner) => *owner,
            Self::ClaudeHook | Self::InProcess(_) | Self::RulesOnly => ApprovalOwner::Rtk,
        }
    }

    /// What this agent's hook would do with `cmd` — the same answer it gives at
    /// runtime, including discarding a rewrite that changed nothing and
    /// relaxing the default ask the agent would only ask about twice.
    pub(crate) fn decide(&self, cmd: &str) -> HookDecision {
        if matches!(self, Self::ClaudeHook) {
            let permissions = super::permissions::check_claude_hook_command(cmd);
            return decide_for_claude_hook_at(cmd, &permissions, None, None);
        }
        let verdict = self.verdict(cmd);
        self.approval_owner().apply(
            decide_for_agent(cmd, verdict, DenyRules::Unattested),
            verdict,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::permissions::DenyRules;

    // --- #3864: Claude Code worktree isolation ---

    #[test]
    fn in_claude_worktree_matches_only_managed_worktree_paths() {
        assert!(in_claude_worktree("/repo/.claude/worktrees/feat-x"));
        assert!(in_claude_worktree("/repo/.claude/worktrees/feat-x/src"));
        assert!(!in_claude_worktree("/repo"));
        assert!(!in_claude_worktree("/repo/.claude/worktrees"));
        assert!(!in_claude_worktree("/repo/worktrees/feat-x"));
        assert!(!in_claude_worktree("/repo/.claude/skills/feat-x"));
    }

    // --- #4634: worktrees outside .claude/worktrees/ via transcript ---

    const WT_ENTER: &str = r#"{"type":"worktree-state","worktreeSession":{"originalCwd":"/repo","worktreePath":"/tmp/ext-wt"}}"#;
    const WT_EXIT: &str = r#"{"type":"worktree-state","worktreeSession":null}"#;

    fn write_transcript(dir: &std::path::Path, name: &str, contents: &[u8]) -> String {
        let path = dir.join(name);
        std::fs::write(&path, contents).expect("write transcript");
        path.to_str().expect("utf-8 path").to_string()
    }

    #[test]
    fn cmd_mentions_git_filters_non_git_commands() {
        assert!(cmd_mentions_git("git status"));
        assert!(cmd_mentions_git("git.exe status"));
        assert!(cmd_mentions_git("GIT.EXE diff"));
        assert!(cmd_mentions_git("/usr/bin/git log"));
        assert!(cmd_mentions_git("cargo build && git status"));
        assert!(!cmd_mentions_git("cargo build"));
        assert!(!cmd_mentions_git("ls -la"));
        assert!(!cmd_mentions_git(""));
    }

    #[test]
    fn transcript_in_worktree_tracks_enter_exit_and_reenter() {
        let tmp = crate::core::test_isolation::tempdir();

        let enter_only = write_transcript(
            tmp.path(),
            "enter.jsonl",
            format!("{WT_ENTER}\n{{\"type\":\"assistant\",\"text\":\"ok\"}}\n").as_bytes(),
        );
        assert!(transcript_in_worktree(&enter_only));

        let exited = write_transcript(
            tmp.path(),
            "exit.jsonl",
            format!("{WT_ENTER}\n{WT_EXIT}\n{{\"type\":\"assistant\",\"text\":\"ok\"}}\n")
                .as_bytes(),
        );
        assert!(!transcript_in_worktree(&exited));

        let reentered = write_transcript(
            tmp.path(),
            "reenter.jsonl",
            format!("{WT_ENTER}\n{WT_EXIT}\n{WT_ENTER}\n").as_bytes(),
        );
        assert!(transcript_in_worktree(&reentered));
    }

    #[test]
    fn transcript_in_worktree_ignores_non_state_messages_and_bad_records() {
        let tmp = crate::core::test_isolation::tempdir();

        let fake_assistant = r#"{"type":"assistant","message":{"content":"\"type\":\"worktree-state\",\"worktreeSession\":{}"}}"#;
        let fake_user = r#"{"type":"user","content":"worktree-state worktreeSession:{}"}"#;
        let spoof = write_transcript(
            tmp.path(),
            "spoof.jsonl",
            format!("{fake_user}\n{fake_assistant}\n").as_bytes(),
        );
        assert!(!transcript_in_worktree(&spoof));

        let missing_field = write_transcript(
            tmp.path(),
            "missing_field.jsonl",
            format!("{WT_ENTER}\n{{\"type\":\"worktree-state\"}}\n{{\"type\":\"worktree-state\",\"worktreeSession\":\"oops\"}}\n").as_bytes(),
        );
        assert!(transcript_in_worktree(&missing_field));
    }

    #[test]
    fn transcript_in_worktree_finds_entry_past_512kib_tail() {
        let tmp = crate::core::test_isolation::tempdir();
        let mut bytes = format!("{WT_ENTER}\n").into_bytes();
        let filler = format!(
            "{{\"type\":\"assistant\",\"text\":\"{}\"}}\n",
            "x".repeat(1000)
        );
        while bytes.len() < 600 * 1024 {
            bytes.extend_from_slice(filler.as_bytes());
        }
        let path = write_transcript(tmp.path(), "large.jsonl", &bytes);
        assert!(transcript_in_worktree(&path));
    }

    #[test]
    fn transcript_in_worktree_handles_chunk_boundaries_crlf_and_no_trailing_newline() {
        let tmp = crate::core::test_isolation::tempdir();

        let single = write_transcript(tmp.path(), "single.jsonl", WT_ENTER.as_bytes());
        assert!(transcript_in_worktree(&single));

        let crlf = write_transcript(
            tmp.path(),
            "crlf.jsonl",
            format!("{WT_ENTER}\r\n{{\"type\":\"user\",\"text\":\"hi\"}}\r\n").as_bytes(),
        );
        assert!(transcript_in_worktree_with_limits(&crlf, 32, 4096, 1024));

        // Force the entry line to span multiple chunks and test a newline on the boundary.
        let content = format!(
            "{{\"a\":1}}\n{WT_ENTER}\n{}\n",
            "{\"type\":\"assistant\",\"text\":\"pad\"}"
        );
        let straddle = write_transcript(tmp.path(), "straddle.jsonl", content.as_bytes());
        for chunk in 16..=40 {
            assert!(
                transcript_in_worktree_with_limits(&straddle, chunk, 4096, 1024),
                "failed for chunk={chunk}"
            );
        }
    }

    #[test]
    fn transcript_in_worktree_skips_oversized_line_and_honors_scan_cap() {
        let tmp = crate::core::test_isolation::tempdir();

        let big_line = format!(
            "{{\"type\":\"assistant\",\"text\":\"{}\"}}",
            "y".repeat(256)
        );
        let content = format!("{WT_ENTER}\n{big_line}\n{{\"type\":\"user\",\"text\":\"ok\"}}\n");
        let path = write_transcript(tmp.path(), "oversized.jsonl", content.as_bytes());
        assert!(transcript_in_worktree_with_limits(&path, 32, 4096, 128));
        assert!(!transcript_in_worktree_with_limits(&path, 32, 200, 512));
    }

    #[test]
    fn transcript_in_worktree_falls_back_on_errors_and_garbage() {
        let tmp = crate::core::test_isolation::tempdir();

        assert!(!transcript_in_worktree(""));
        assert!(!transcript_in_worktree(
            tmp.path().join("does-not-exist.jsonl").to_str().unwrap()
        ));
        assert!(!transcript_in_worktree(tmp.path().to_str().unwrap()));

        let empty = write_transcript(tmp.path(), "empty.jsonl", b"");
        assert!(!transcript_in_worktree(&empty));

        let invalid_utf8 = write_transcript(
            tmp.path(),
            "utf8.jsonl",
            b"{\"type\":\"worktree-state\",\"worktreeSession\":{},\"x\":\"\xff\xfe\"}\n",
        );
        assert!(!transcript_in_worktree(&invalid_utf8));

        let partial = write_transcript(
            tmp.path(),
            "partial.jsonl",
            b"{\"type\":\"worktree-state\",\"worktreeSession\":{",
        );
        assert!(!transcript_in_worktree(&partial));
    }

    #[test]
    fn claude_worktree_leaves_git_plain_but_rewrites_the_rest() {
        let wt = Some("/repo/.claude/worktrees/feat-x");
        assert_eq!(
            decide_for_agent_at(
                "git status",
                PermissionVerdict::Default,
                DenyRules::Unattested,
                wt
            ),
            HookDecision::Defer
        );
        assert_eq!(
            decide_for_agent_at(
                "git status && cargo build",
                PermissionVerdict::Allow,
                DenyRules::Unattested,
                wt
            ),
            HookDecision::AllowRewrite("git status && rtk cargo build".into())
        );
        assert_eq!(
            decide_for_agent_at(
                "git log -1 --oneline",
                PermissionVerdict::Allow,
                DenyRules::Unattested,
                wt
            ),
            HookDecision::Defer
        );
        assert_eq!(
            decide_for_agent_at(
                "git status",
                PermissionVerdict::Allow,
                DenyRules::Unattested,
                Some("/repo")
            ),
            HookDecision::AllowRewrite("rtk git status".into())
        );
    }

    /// The worktree exclusion is added to the user's `exclude_commands`, not
    /// substituted for them.
    #[test]
    fn claude_worktree_keeps_the_configured_exclusions() {
        let tmp = crate::core::test_isolation::tempdir();
        crate::core::test_isolation::with_root(tmp.path(), || {
            let config = crate::core::user_dirs::config().expect("a test build has a config dir");
            std::fs::create_dir_all(&config).expect("create config dir");
            std::fs::write(
                config.join(crate::core::constants::CONFIG_TOML),
                "[hooks]\nexclude_commands = [\"cargo\"]\n",
            )
            .expect("write config.toml");

            let wt = Some("/repo/.claude/worktrees/feat-x");
            assert_eq!(
                decide_for_agent_at(
                    "cargo test",
                    PermissionVerdict::Allow,
                    DenyRules::Unattested,
                    wt
                ),
                HookDecision::Defer
            );
            assert_eq!(
                decide_for_agent_at(
                    "git status",
                    PermissionVerdict::Allow,
                    DenyRules::Unattested,
                    wt
                ),
                HookDecision::Defer
            );
            assert_eq!(
                decide_for_agent_at(
                    "ls -la",
                    PermissionVerdict::Allow,
                    DenyRules::Unattested,
                    wt
                ),
                HookDecision::AllowRewrite("rtk ls -la".into())
            );
        });
    }

    /// A rewritable command with no rule matching it is an ask-rewrite, never
    /// an allow-rewrite (#1155).
    #[test]
    fn default_verdict_asks_rather_than_allows() {
        assert!(matches!(
            decide_with_params(
                "git status",
                PermissionVerdict::Default,
                &[],
                &[],
                DenyRules::NoneConfigured
            ),
            HookDecision::AskRewrite(_, AskOwner::Host)
        ));
    }

    #[test]
    fn explicit_allow_permits_the_rewrite() {
        assert!(matches!(
            decide_with_params(
                "git status",
                PermissionVerdict::Allow,
                &[],
                &[],
                DenyRules::NoneConfigured
            ),
            HookDecision::AllowRewrite(_)
        ));
    }

    #[test]
    fn deny_wins_before_anything_else() {
        assert_eq!(
            decide_with_params(
                "git status",
                PermissionVerdict::Deny,
                &[],
                &[],
                DenyRules::NoneConfigured
            ),
            HookDecision::Deny
        );
    }

    #[test]
    fn command_without_an_rtk_equivalent_defers() {
        assert_eq!(
            decide_with_params(
                "htop",
                PermissionVerdict::Default,
                &[],
                &[],
                DenyRules::NoneConfigured
            ),
            HookDecision::Defer
        );
    }

    #[test]
    fn defer_verdict_defers_a_rewritable_command() {
        assert_eq!(
            decide_with_params(
                "env bash -c 'git push'",
                PermissionVerdict::Defer,
                &[],
                &[],
                DenyRules::Unattested
            ),
            HookDecision::Defer
        );
        assert!(matches!(
            decide_with_params(
                "env bash -c 'git push'",
                PermissionVerdict::Ask,
                &[],
                &[],
                DenyRules::Unattested
            ),
            HookDecision::AskRewrite(_, AskOwner::Host)
        ));
    }

    /// Refused whatever the verdict: the permission gate can't decompose these
    /// into segments it can check, so a rewrite could carry an unchecked
    /// command past an allow rule.
    #[test]
    fn unattestable_constructs_defer() {
        for cmd in [
            "git status `rm -rf /tmp/x`",
            "git status $(rm -rf /tmp/x)",
            "git log --pretty=\"$(rm -rf /tmp/x)\"",
            "git log > /tmp/out.txt",
        ] {
            assert_eq!(
                decide_with_params(
                    cmd,
                    PermissionVerdict::Default,
                    &[],
                    &[],
                    DenyRules::NoneConfigured
                ),
                HookDecision::Defer,
                "cmd: {cmd}"
            );
        }
    }

    /// A file-descriptor dup is not a file target — the rewrite still happens.
    #[test]
    fn fd_dup_redirect_still_rewrites() {
        assert!(matches!(
            decide_with_params(
                "git status 2>&1",
                PermissionVerdict::Default,
                &[],
                &[],
                DenyRules::NoneConfigured
            ),
            HookDecision::AskRewrite(_, AskOwner::Host)
        ));
    }

    #[test]
    fn heredoc_defers() {
        assert_eq!(
            decide_with_params(
                "cat <<'EOF'\nhello\nEOF",
                PermissionVerdict::Default,
                &[],
                &[],
                DenyRules::NoneConfigured,
            ),
            HookDecision::Defer
        );
    }

    /// `decide` itself reports a no-op rewrite as a normal one; only
    /// `suppress_identity` turns it into a defer. `rtk rewrite` depends on the
    /// former, the in-process hosts on the latter.
    #[test]
    fn identity_rewrite_is_reported_and_only_suppressed_on_request() {
        let cmd = "rtk git status";
        let decided = decide_with_params(
            cmd,
            PermissionVerdict::Default,
            &[],
            &[],
            DenyRules::NoneConfigured,
        );
        assert_eq!(
            decided,
            HookDecision::AskRewrite(cmd.to_string(), AskOwner::Host)
        );
        assert_eq!(suppress_identity(cmd, decided), HookDecision::Defer);
    }

    mod fish_wrap {
        use super::super::{AskOwner, HookDecision, decide_with_attestation, decide_with_wrap};
        use crate::hooks::permissions::{DenyRules, PermissionVerdict};

        /// Real classification and assembly, with the environment gates pinned
        /// open so the answer does not depend on a local `fish`.
        fn wrap_stub(cmd: &str) -> Option<String> {
            crate::discover::fish_script::try_wrap_gated(cmd, true)
        }

        /// Wrap unavailable: no fish binary, flag off, or Windows.
        fn wrap_none(_cmd: &str) -> Option<String> {
            None
        }

        #[cfg(not(windows))]
        #[test]
        fn fish_script_is_wrapped_as_ask() {
            assert_eq!(
                decide_with_wrap(
                    "test -d src; and git status",
                    PermissionVerdict::Default,
                    &[],
                    &[],
                    DenyRules::NoneConfigured,
                    wrap_stub
                ),
                HookDecision::AskRewrite(
                    "rtk run --shell fish -c 'test -d src; and git status'".to_string(),
                    AskOwner::Hook
                )
            );
        }

        /// The wrap used to cost every saving the rewrite rules deliver for the
        /// script's own commands. They are rewritten first, inside the wrap.
        #[cfg(not(windows))]
        #[test]
        fn fish_script_keeps_the_rewrite_it_would_have_had() {
            assert_eq!(
                decide_with_wrap(
                    "git diff HEAD~3 HEAD; and true",
                    PermissionVerdict::Default,
                    &[],
                    &[],
                    DenyRules::NoneConfigured,
                    wrap_stub
                ),
                HookDecision::AskRewrite(
                    "rtk run --shell fish -c 'rtk git diff HEAD~3 HEAD; and true'".to_string(),
                    AskOwner::Hook
                )
            );
        }

        /// A caller that cannot show there is nothing to escape decides exactly
        /// as it would if the wrap did not exist.
        ///
        /// Once the script reaches a fish, RTK's segmenters no longer describe
        /// what runs: fish starts a command where bash has no grammar — the
        /// condition of an `if`/`while`, the right side of `and`/`or`/`not` —
        /// and resolves words at run time. So the question is not asked about
        /// the script at all; `Unattested` is answer enough.
        #[cfg(not(windows))]
        #[test]
        fn an_unattested_caller_never_wraps() {
            for cmd in [
                "test -d src; and git status",
                "if test -d src\n  git status\nend",
                "begin\n  git status\nend",
            ] {
                assert_eq!(
                    decide_with_wrap(
                        cmd,
                        PermissionVerdict::Default,
                        &[],
                        &[],
                        DenyRules::Unattested,
                        |_| panic!("unattested callers must not probe fish")
                    ),
                    decide_with_wrap(
                        cmd,
                        PermissionVerdict::Default,
                        &[],
                        &[],
                        DenyRules::Unattested,
                        wrap_none
                    ),
                    "{cmd:?}"
                );
            }
        }

        /// …and with the rules read and none denying, the wrap is offered.
        #[cfg(not(windows))]
        #[test]
        fn a_host_with_no_deny_rule_wraps() {
            assert_eq!(
                decide_with_wrap(
                    "test -d src; and git status",
                    PermissionVerdict::Default,
                    &[],
                    &[],
                    DenyRules::NoneConfigured,
                    wrap_stub
                ),
                HookDecision::AskRewrite(
                    "rtk run --shell fish -c 'test -d src; and git status'".to_string(),
                    AskOwner::Hook
                )
            );
        }

        /// The rewrite inside the wrap honours the same configuration the
        /// unwrapped path does.
        #[cfg(not(windows))]
        #[test]
        fn the_nested_rewrite_honours_exclusions() {
            assert_eq!(
                decide_with_wrap(
                    "git diff HEAD~3 HEAD; and true",
                    PermissionVerdict::Default,
                    &["git".to_string()],
                    &[],
                    DenyRules::NoneConfigured,
                    wrap_stub
                ),
                HookDecision::AskRewrite(
                    "rtk run --shell fish -c 'git diff HEAD~3 HEAD; and true'".to_string(),
                    AskOwner::Hook
                )
            );
        }

        /// An explicit allow rule cannot promote the wrap: the script's content
        /// was never parsed, so `Ask` is its strongest verdict.
        #[cfg(not(windows))]
        #[test]
        fn fish_wrap_is_never_auto_allowed() {
            assert!(matches!(
                decide_with_wrap(
                    "test -d src; and git status",
                    PermissionVerdict::Allow,
                    &[],
                    &[],
                    DenyRules::NoneConfigured,
                    wrap_stub
                ),
                HookDecision::AskRewrite(_, AskOwner::Hook)
            ));
        }

        /// A deny rule still wins: the wrap is never consulted.
        #[test]
        fn deny_outranks_the_wrap() {
            assert_eq!(
                decide_with_attestation(
                    "test -d src; and git status",
                    PermissionVerdict::Deny,
                    &[],
                    &[],
                    Some(|| panic!("denied commands must not be attested")),
                    |_| panic!("denied commands must not probe fish")
                ),
                HookDecision::Deny
            );
        }

        #[test]
        fn without_a_wrap_the_command_takes_its_usual_path() {
            // No fish available: `and git status` is just a command bash would
            // run, and nothing in it is rewritable, so the decision defers.
            assert_eq!(
                decide_with_attestation(
                    "test -d src; and git status",
                    PermissionVerdict::Default,
                    &[],
                    &[],
                    Some(|| panic!("a refused wrap must not be attested")),
                    wrap_none
                ),
                HookDecision::Defer
            );
        }

        #[test]
        fn posix_script_is_not_wrapped() {
            assert!(matches!(
                decide_with_wrap(
                    "git status; if true; then echo x; fi",
                    PermissionVerdict::Default,
                    &[],
                    &[],
                    DenyRules::NoneConfigured,
                    wrap_stub
                ),
                HookDecision::AskRewrite(rewritten, AskOwner::Host) if rewritten.starts_with("rtk git status")
            ));
        }
    }

    /// Suppression only fires on an actual no-op — a real rewrite is untouched.
    #[test]
    fn suppress_identity_leaves_a_real_rewrite_alone() {
        let decided = decide_with_params(
            "git status",
            PermissionVerdict::Allow,
            &[],
            &[],
            DenyRules::NoneConfigured,
        );
        assert_eq!(
            suppress_identity("git status", decided),
            HookDecision::AllowRewrite("rtk git status".to_string())
        );
    }

    /// Suppression only ever collapses a rewrite: a decision that carries no
    /// rewritten command passes through untouched, so it can never mask a deny.
    #[test]
    fn suppress_identity_passes_deny_and_defer_through() {
        assert_eq!(
            suppress_identity("x", HookDecision::Deny),
            HookDecision::Deny
        );
        assert_eq!(
            suppress_identity("x", HookDecision::Defer),
            HookDecision::Defer
        );
    }

    /// Only an ask the host may judge is dropped as a no-op: one the hook owns
    /// keeps its explicit ask, whatever the text.
    #[test]
    fn suppress_identity_keeps_an_ask_the_hook_owns() {
        let cmd = "rtk run --shell fish -c 'test -d src; and git status'";
        assert_eq!(
            suppress_identity(
                cmd,
                HookDecision::AskRewrite(cmd.to_string(), AskOwner::Hook)
            ),
            HookDecision::AskRewrite(cmd.to_string(), AskOwner::Hook)
        );
        assert_eq!(
            suppress_identity(
                cmd,
                HookDecision::AskRewrite(cmd.to_string(), AskOwner::Host)
            ),
            HookDecision::Defer
        );
    }

    /// Every install target `rtk` supports must resolve, or `rtk hook check`
    /// rejects an agent the user really installed. Derived from `AgentTarget`
    /// so a new variant fails here instead of silently going unanswerable.
    #[test]
    fn agent_path_covers_every_install_target() {
        use clap::ValueEnum;

        for variant in crate::AgentTarget::value_variants() {
            let name = variant
                .to_possible_value()
                .expect("AgentTarget variant is not skipped")
                .get_name()
                .to_string();
            assert!(
                AgentPath::lookup(&name).is_some(),
                "unmapped AgentTarget: {name}"
            );
            assert!(
                AgentPath::AGENTS.contains(&name.as_str()),
                "AgentTarget missing from the error message: {name}"
            );
        }

        // Install targets reached by a flag rather than an `AgentTarget`
        // variant, so the loop above cannot see them.
        for name in ["codex", "copilot", "gemini", "openclaw", "opencode"] {
            assert!(AgentPath::lookup(name).is_some(), "unmapped: {name}");
            assert!(AgentPath::AGENTS.contains(&name), "not listed: {name}");
        }
    }

    /// OpenCode decides in-process against its own rules. On `ViaRewrite` the
    /// plugin and `rtk hook check --agent opencode` would silently drift back
    /// to judging against Claude Code's settings (#4195).
    #[test]
    fn opencode_is_judged_in_process_against_its_own_host() {
        assert!(matches!(
            AgentPath::lookup("opencode"),
            Some(AgentPath::InProcess(Host::OpenCode))
        ));
    }

    /// Everything advertised in the error message must actually resolve.
    #[test]
    fn every_listed_agent_resolves() {
        for name in AgentPath::AGENTS {
            assert!(
                AgentPath::lookup(name).is_some(),
                "listed but unmapped: {name}"
            );
        }
    }

    /// The verdict an agent's path judges `cmd` against — the hook's own,
    /// including a host whose rule source is not Claude-shaped.
    fn verdict_for(path: &AgentPath, cmd: &str) -> PermissionVerdict {
        path.verdict(cmd)
    }

    #[test]
    fn agent_path_rejects_the_unknown() {
        assert!(AgentPath::lookup("nope").is_none());
        assert!(AgentPath::lookup("").is_none());
        assert!(AgentPath::lookup("Claude").is_none());
    }

    #[test]
    fn codex_uses_shared_decision_without_claiming_permission() {
        assert!(matches!(
            AgentPath::lookup("codex"),
            Some(AgentPath::InProcess(Host::Codex))
        ));
        assert_eq!(
            verdict_for(&AgentPath::InProcess(Host::Codex), "git status"),
            PermissionVerdict::Default
        );
        let (deny, ask, allow) = super::super::permissions::load_rules_for(Host::Codex);
        assert!(deny.is_empty() && ask.is_empty() && allow.is_empty());
    }

    #[test]
    fn antigravity_uses_shared_decision_without_claiming_permission() {
        assert!(matches!(
            AgentPath::lookup("antigravity"),
            Some(AgentPath::InProcess(Host::Antigravity))
        ));
        assert_eq!(
            verdict_for(&AgentPath::InProcess(Host::Antigravity), "git status"),
            PermissionVerdict::Default
        );
        let (deny, ask, allow) = super::super::permissions::load_rules_for(Host::Antigravity);
        assert!(deny.is_empty() && ask.is_empty() && allow.is_empty());
    }

    /// A rules-file agent has no hook and no permission rules, so its answer
    /// must not depend on any host's settings.
    #[test]
    fn rules_only_agent_uses_the_default_verdict() {
        assert_eq!(
            verdict_for(&AgentPath::RulesOnly, "git status"),
            PermissionVerdict::Default
        );
    }

    /// The load-bearing property of [`ApprovalOwner`]: it relaxes the
    /// *default* ask and touches nothing else. A deny reaching `AllowRewrite`
    /// would auto-apply a command the user forbade, so it is asserted directly
    /// rather than left to the exit-code layer. An explicit ask is a rule the
    /// user wrote and must survive.
    #[test]
    fn a_delegate_owning_approval_relaxes_the_default_ask_only() {
        let rewritten = || "rtk git status".to_string();
        let wrapped = || "rtk run --shell fish -c 'rtk git status; and true'".to_string();
        assert_eq!(
            ApprovalOwner::Delegate.apply(
                HookDecision::AskRewrite(rewritten(), AskOwner::Host),
                PermissionVerdict::Default
            ),
            HookDecision::AllowRewrite(rewritten())
        );
        assert_eq!(
            ApprovalOwner::Delegate.apply(
                HookDecision::AskRewrite(wrapped(), AskOwner::Hook),
                PermissionVerdict::Default
            ),
            HookDecision::AskRewrite(wrapped(), AskOwner::Hook)
        );
        assert_eq!(
            ApprovalOwner::Delegate.apply(
                HookDecision::AskRewrite(rewritten(), AskOwner::Host),
                PermissionVerdict::Ask
            ),
            HookDecision::AskRewrite(rewritten(), AskOwner::Host)
        );
        assert_eq!(
            ApprovalOwner::Delegate.apply(HookDecision::Deny, PermissionVerdict::Default),
            HookDecision::Deny
        );
        assert_eq!(
            ApprovalOwner::Delegate.apply(HookDecision::Defer, PermissionVerdict::Default),
            HookDecision::Defer
        );
        assert_eq!(
            ApprovalOwner::Delegate.apply(
                HookDecision::AllowRewrite(rewritten()),
                PermissionVerdict::Allow
            ),
            HookDecision::AllowRewrite(rewritten())
        );
    }

    /// The default owner is the identity, so nothing moves for the delegates
    /// that read RTK's exit code as the permission decision.
    #[test]
    fn rtk_owning_approval_changes_no_decision() {
        for (verdict, decision) in [
            (
                PermissionVerdict::Ask,
                HookDecision::AskRewrite("rtk git status".to_string(), AskOwner::Host),
            ),
            (
                PermissionVerdict::Allow,
                HookDecision::AllowRewrite("rtk git status".to_string()),
            ),
            (PermissionVerdict::Deny, HookDecision::Deny),
            (PermissionVerdict::Default, HookDecision::Defer),
        ] {
            let expected = match &decision {
                HookDecision::AskRewrite(r, owner) => HookDecision::AskRewrite(r.clone(), *owner),
                HookDecision::AllowRewrite(r) => HookDecision::AllowRewrite(r.clone()),
                HookDecision::Deny => HookDecision::Deny,
                HookDecision::Defer => HookDecision::Defer,
            };
            assert_eq!(ApprovalOwner::Rtk.apply(decision, verdict), expected);
        }
    }

    /// OpenClaw is the only agent that owns approval, and it is still judged
    /// against Claude Code's rules -- including their deny list, which is what
    /// keeps an explicit deny enforced there.
    #[test]
    fn openclaw_is_the_only_agent_that_owns_approval() {
        for name in AgentPath::AGENTS {
            let owner = AgentPath::lookup(name)
                .expect("listed agent resolves")
                .approval_owner();
            let expected = if *name == "openclaw" {
                ApprovalOwner::Delegate
            } else {
                ApprovalOwner::Rtk
            };
            assert_eq!(owner, expected, "agent: {name}");
        }

        assert!(matches!(
            AgentPath::lookup("openclaw"),
            Some(AgentPath::ViaRewrite(ApprovalOwner::Delegate))
        ));
        assert_eq!(
            verdict_for(
                &AgentPath::lookup("openclaw").expect("openclaw resolves"),
                "git status"
            ),
            super::super::permissions::check_command_for("git status", Host::Claude),
            "naming a host must not change whose rules are read"
        );
    }

    /// The environment name resolves through [`AgentPath::lookup`], so there
    /// is one vocabulary; everything else is the stricter default.
    #[test]
    fn the_host_environment_variable_fails_closed() {
        user_env::with_vars(&[(REWRITE_HOST_ENV, Some("openclaw"))], || {
            assert_eq!(ApprovalOwner::from_env(), ApprovalOwner::Delegate);
        });
        for name in [
            // Not a delegate at all: an in-process host cannot claim the
            // relaxation by naming itself on the `rtk rewrite` path.
            "claude",
            "cursor",
            "codex",
            "vibe", // Delegates that keep RTK's gate.
            "pi",
            "hermes",
            "opencode",
            "omp", // Nothing that resolves at all.
            "open-claw",
            "OpenClaw",
            "openclaw ",
            "",
            "nope",
        ] {
            user_env::with_vars(&[(REWRITE_HOST_ENV, Some(name))], || {
                assert_eq!(
                    ApprovalOwner::from_env(),
                    ApprovalOwner::Rtk,
                    "name: {name:?}"
                );
            });
        }
        user_env::with_vars(&[(REWRITE_HOST_ENV, None)], || {
            assert_eq!(ApprovalOwner::from_env(), ApprovalOwner::Rtk);
        });
    }
}
