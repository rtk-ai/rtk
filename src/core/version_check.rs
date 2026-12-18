//! New-release notice (#725): tell the human a newer rtk is out, never the model.
//!
//! **Learning the latest release.** At most once a day, a command that finishes
//! spawns `rtk update-check` as a detached process and moves on; nothing waits on
//! the network. The child reads the tag from the redirect of `/releases/latest`
//! (a few hundred bytes, no GitHub API quota), which is how `install.sh` finds it
//! too, and records it in `version_check.json` in rtk's data directory. A thread
//! would die with the command that started it, usually before GitHub answers; a
//! process outlives it. The attempt is claimed before the spawn, so concurrent
//! commands do not all fetch, and a failed attempt is retried after
//! [`RETRY_AFTER_FAILURE_SECS`].
//!
//! **Telling the human.** Two kinds of surface, both kept out of the model:
//! - a terminal (`rtk --version`, `rtk gain`): the notice goes to stderr only when
//!   stderr is a terminal, because an agent runs these through a shell whose
//!   output reaches the model;
//! - an agent's UI, through the hook field each agent shows the user and does not
//!   send to the model (see `hooks::hook_cmd::NoticeField`). There it is shown
//!   once per release, shared by every agent ([`take_hook_notice`]).
//!
//! **Installing it.** Off unless `[updates] install = true`. The same detached
//! child that learned of a newer release then installs it, through
//! [`self_update::install_release`] (SHA-256 from the release's `checksums.txt`,
//! a trial run of the new binary, a swap that puts the old one back on failure),
//! and only where nothing else owns the binary ([`self_update::refusal`]). The
//! next command is the new rtk, and the human is told once that it updated
//! itself. A release whose install failed is not tried again by itself: the
//! usual notice appears instead, and `rtk update` shows why. `rtk update` is the
//! same install, asked for by hand ([`run_update`]).
//!
//! Off with `RTK_NO_UPDATE_CHECK=1`, `[updates] check = false` in config.toml, or
//! under CI. Off means no request, no notice and no install.

use crate::core::self_update::{self, InstallKind};
use crate::core::{config, http, user_dirs, user_env, utils};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How old a successful check may get before the next one.
const CHECK_INTERVAL_SECS: u64 = 24 * 3600;
/// How long a started attempt holds off the next one: the child usually answers
/// in a second, so an attempt older than this failed or was killed.
const RETRY_AFTER_FAILURE_SECS: u64 = 6 * 3600;
const STATE_FILE: &str = "version_check.json";
const LATEST_RELEASE_URL: &str = "https://github.com/rtk-ai/rtk/releases/latest";
const RELEASES_URL: &str = "https://github.com/rtk-ai/rtk/releases";
/// The child has no one waiting on it, so it can afford a patient request.
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest install error kept in the state file.
const MAX_ERROR_CHARS: usize = 300;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct State {
    /// The latest release tag, as GitHub names it (`v0.50.0`).
    #[serde(default)]
    latest: String,
    /// When `latest` was last confirmed.
    #[serde(default)]
    checked_at: u64,
    /// When the last attempt was claimed, successful or not.
    #[serde(default)]
    attempted_at: u64,
    /// The release an agent UI last announced.
    #[serde(default)]
    announced: String,
    /// A release rtk installed by itself that the user has not been told of yet.
    #[serde(default)]
    installed: String,
    /// The release whose automatic install failed. It is not tried again by
    /// itself; a later release is.
    #[serde(default)]
    install_failed: String,
    /// Why it failed, in words, for `rtk update --check`.
    #[serde(default)]
    install_error: String,
}

/// What there is to tell the user about releases.
#[derive(Debug, PartialEq, Eq)]
enum News<'a> {
    /// rtk updated itself to the version now running.
    Installed,
    /// A newer release is out.
    Available(&'a str),
}

impl State {
    fn check_due(&self, now: u64) -> bool {
        now.saturating_sub(self.checked_at) >= CHECK_INTERVAL_SECS
            && now.saturating_sub(self.attempted_at) >= RETRY_AFTER_FAILURE_SECS
    }

    /// The release to tell the user about: `latest`, when it is newer than the
    /// running binary.
    fn newer_release(&self, current: &str) -> Option<&str> {
        is_newer(&self.latest, current).then_some(self.latest.as_str())
    }

    fn news(&self, current: &str) -> Option<News<'_>> {
        // Only the binary that install produced says so: `installed` naming
        // another version is a leftover (the user went back, or moved on).
        if same_version(&self.installed, current) {
            return Some(News::Installed);
        }
        self.newer_release(current).map(News::Available)
    }
}

// ── Versions ──────────────────────────────────────────────────

/// `v1.2.3`, `1.2.3` and `1.2.3-rc.1` as `(1, 2, 3)`; `None` for anything else.
/// A pre-release counts as its release: rtk does not publish them as latest.
fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let core = s.trim().trim_start_matches('v');
    let core = core.split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
    let version = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(version)
}

/// Whether `latest` is a later release than `current`. An unparsable side is
/// never newer, so a garbled answer from GitHub cannot raise a notice.
fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

/// Whether both name the same release; an unparsable side never does.
fn same_version(a: &str, b: &str) -> bool {
    parse_version(a).is_some_and(|version| Some(version) == parse_version(b))
}

/// The tag a `/releases/latest` redirect points to
/// (`https://github.com/rtk-ai/rtk/releases/tag/v0.50.0` → `v0.50.0`).
fn tag_from_location(location: &str) -> Option<String> {
    let (_, rest) = location.split_once("/releases/tag/")?;
    let tag = rest.split(['?', '#', '/']).next()?;
    (parse_version(tag).is_some() && self_update::is_plain_tag(tag)).then(|| tag.to_string())
}

// ── Upgrade command ───────────────────────────────────────────

/// The command that upgrades the rtk at `exe`, judged by where it is installed;
/// `None` when the path says nothing about how it got there. A binary nothing
/// else owns upgrades with `rtk update`, except on Windows, where rtk does not
/// replace itself.
fn upgrade_command(exe: &str, windows: bool) -> Option<String> {
    let path = exe.replace('\\', "/");
    match self_update::install_kind(exe) {
        InstallKind::Homebrew => {
            // The formula is the directory under Cellar: `rtk`, or `rtk-oss`.
            let (_, rest) = path.split_once("/Cellar/")?;
            let formula = rest.split('/').next().filter(|f| !f.is_empty())?;
            Some(format!("brew upgrade {formula}"))
        }
        InstallKind::Winget => Some("winget upgrade rtk-ai.rtk".to_string()),
        InstallKind::SourceBuild => path.contains("/.cargo/bin/").then(|| {
            let edition = if cfg!(feature = "engine") {
                ""
            } else {
                " --no-default-features"
            };
            format!(
                "cargo install --git https://github.com/rtk-ai/rtk --branch master rtk{edition}"
            )
        }),
        InstallKind::SystemPackage => None,
        InstallKind::Standalone if exe.is_empty() => None,
        InstallKind::Standalone if !windows => Some("rtk update".to_string()),
        InstallKind::Standalone => path.contains("/.local/bin/").then(|| {
            let edition = if cfg!(feature = "engine") {
                ""
            } else {
                "RTK_EDITION=oss "
            };
            format!(
                "curl -fsSL https://raw.githubusercontent.com/rtk-ai/rtk/refs/heads/master/install.sh | {edition}sh"
            )
        }),
    }
}

/// The notice for `latest`: `[rtk] v0.50.0 is out (you have 0.49.0). Upgrade: …`.
fn notice_text(latest: &str, current: &str, upgrade: Option<&str>) -> String {
    let how = match upgrade {
        Some(cmd) => format!("Upgrade: {cmd}"),
        None => format!("See {RELEASES_URL}"),
    };
    format!("[rtk] {latest} is out (you have {current}). {how}")
}

/// The notice after an automatic install, by the binary it produced.
fn installed_text(current: &str) -> String {
    format!(
        "[rtk] updated itself to v{current} ([updates] install = true). What's new: {RELEASES_URL}/tag/v{current}"
    )
}

fn current_exe_path() -> String {
    std::env::current_exe()
        .map(|exe| std::fs::canonicalize(&exe).unwrap_or(exe))
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

// ── State ─────────────────────────────────────────────────────

fn state_path() -> Option<PathBuf> {
    Some(user_dirs::data()?.join(STATE_FILE))
}

fn load_state(path: &Path) -> State {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Written through a temp file and a rename, so a reader never sees half of it.
/// Returns whether it was written. A caller about to do something it must not
/// repeat (start a check, announce a release) does it only on `true`: where the
/// data directory is read-only, as in an agent's sandbox, nothing would record
/// that it was done, and every later command would do it again.
fn save_state(path: &Path, state: &State) -> bool {
    let (Ok(json), Some(dir)) = (serde_json::to_string(state), path.parent()) else {
        return false;
    };
    let _ = std::fs::create_dir_all(dir);
    let Ok(mut tmp) = tempfile::NamedTempFile::new_in(dir) else {
        return false;
    };
    std::io::Write::write_all(&mut tmp, json.as_bytes()).is_ok() && tmp.persist(path).is_ok()
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Off by environment: the cheap half, checked before anything is read.
fn disabled_by_env() -> bool {
    utils::env_is_some(user_env::var("RTK_NO_UPDATE_CHECK").as_deref())
        || utils::env_is_some(user_env::var("CI").as_deref())
}

/// Off by environment or config. Config is only read once there is something to
/// do (a check due, a notice to show), so the common path stays one small read.
fn disabled() -> bool {
    disabled_by_env() || config::Config::load().is_ok_and(|c| !c.updates.check)
}

// ── Refresh ───────────────────────────────────────────────────

/// Start a check in a detached `rtk update-check` when one is due. Returns at
/// once: the command never waits on the network.
pub fn maybe_refresh() {
    if disabled_by_env() {
        return;
    }
    let Some(path) = state_path() else {
        return;
    };
    let now = now_secs();
    if !load_state(&path).check_due(now) || disabled() {
        return;
    }
    if claim_attempt(&path, now) {
        let _ = spawn_detached_check();
    }
}

/// Claims the attempt before the spawn, so commands running meanwhile see it
/// and skip. Returns whether the claim was recorded; without it no check starts.
fn claim_attempt(path: &Path, now: u64) -> bool {
    let mut state = load_state(path);
    state.attempted_at = now;
    save_state(path, &state)
}

fn spawn_detached_check() -> std::io::Result<()> {
    use std::process::{Command, Stdio};
    let exe = std::env::current_exe()?;
    // nosemgrep: dynamic-command-execution — rtk's own executable, run again with the fixed `update-check` argument
    let mut cmd = Command::new(exe);
    cmd.arg("update-check")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Out of the parent's process group, so an agent that kills a hook's group
    // on exit, or a Ctrl-C at the terminal, leaves the check alone.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    // Not waited on: it outlives this command by design.
    cmd.spawn().map(drop)
}

/// `rtk update-check`: ask GitHub for the latest release and record it. Run by
/// [`maybe_refresh`]; prints nothing.
pub fn run_update_check() {
    let Some(path) = state_path() else {
        return;
    };
    let Some(tag) = fetch_latest_tag() else {
        // `attempted_at` stays, so the next try waits RETRY_AFTER_FAILURE_SECS.
        return;
    };
    // Re-read: an agent may have announced a release while this one ran.
    let mut state = load_state(&path);
    state.latest = tag.clone();
    state.checked_at = now_secs();
    // Nothing is installed from a state that cannot be written: the outcome
    // could not be recorded either, and every check would install again.
    if save_state(&path, &state) {
        install_if_asked(&path, &tag);
    }
}

/// Whether the user asked for new releases to be installed. Read from config
/// only; a config that does not load means no.
fn install_enabled() -> bool {
    !disabled_by_env() && config::Config::load().is_ok_and(|c| c.updates.check && c.updates.install)
}

/// Whether the automatic install goes ahead for `tag`.
fn should_install(state: &State, tag: &str, current: &str, refusal: Option<&str>) -> bool {
    is_newer(tag, current) && state.install_failed != tag && refusal.is_none()
}

fn clip(text: String) -> String {
    match text.char_indices().nth(MAX_ERROR_CHARS) {
        Some((end, _)) => text[..end].to_string(),
        None => text,
    }
}

/// Records how an install of `tag` ended. `announce` is for the automatic
/// install, whose success nobody saw.
fn record_install(path: &Path, tag: &str, outcome: &Result<()>, announce: bool) -> bool {
    let mut state = load_state(path);
    match outcome {
        Ok(()) => {
            state.installed = if announce {
                tag.to_string()
            } else {
                String::new()
            };
            state.install_failed.clear();
            state.install_error.clear();
        }
        Err(e) => {
            state.install_failed = tag.to_string();
            state.install_error = clip(format!("{e:#}"));
        }
    }
    save_state(path, &state)
}

/// The automatic install: `tag` over the running binary, when the user asked
/// for it and nothing else owns that binary. Prints nothing.
fn install_if_asked(path: &Path, tag: &str) {
    let exe = current_exe_path();
    if exe.is_empty() || !install_enabled() {
        return;
    }
    let refusal = self_update::refusal(self_update::install_kind(&exe), cfg!(windows));
    if !should_install(&load_state(path), tag, env!("CARGO_PKG_VERSION"), refusal) {
        return;
    }
    let outcome = self_update::install_release(tag, Path::new(&exe), &mut |_| {});
    record_install(path, tag, &outcome, true);
}

/// `rtk update`: install the latest release over this binary, or with
/// `check_only` say whether there is one. Returns the exit code: 1 when a newer
/// release exists and this rtk is not one `rtk update` replaces.
pub fn run_update(check_only: bool) -> Result<i32> {
    let current = env!("CARGO_PKG_VERSION");
    let tag = fetch_latest_tag().context("could not learn the latest release from GitHub")?;
    let path = state_path();
    if let Some(path) = &path {
        let mut state = load_state(path);
        state.latest = tag.clone();
        state.checked_at = now_secs();
        save_state(path, &state);
    }
    if !is_newer(&tag, current) {
        println!("rtk {current} is up to date (latest release: {tag}).");
        return Ok(0);
    }

    let exe = current_exe_path();
    let upgrade = upgrade_command(&exe, cfg!(windows));
    if check_only {
        println!("{}", notice_text(&tag, current, upgrade.as_deref()));
        let state = path.as_deref().map(load_state).unwrap_or_default();
        if state.install_failed == tag {
            println!(
                "The automatic install of {tag} failed: {}",
                state.install_error
            );
        }
        return Ok(0);
    }

    let refusal = if exe.is_empty() {
        Some("its own path is unknown")
    } else {
        self_update::refusal(self_update::install_kind(&exe), cfg!(windows))
    };
    if let Some(why) = refusal {
        println!(
            "rtk {tag} is out (you have {current}). `rtk update` does not replace this rtk: {why}."
        );
        match upgrade {
            Some(command) => println!("Upgrade with: {command}"),
            None => println!("See {RELEASES_URL}"),
        }
        return Ok(1);
    }

    let outcome =
        self_update::install_release(&tag, Path::new(&exe), &mut |line| println!("{line}"));
    if let Some(path) = &path {
        record_install(path, &tag, &outcome, false);
    }
    outcome?;
    println!("Updated rtk {current} -> {tag}.");
    Ok(0)
}

fn fetch_latest_tag() -> Option<String> {
    let user_agent = format!("rtk/{}", env!("CARGO_PKG_VERSION"));
    // nosemgrep: ureq-outside-telemetry -- reads only the redirect target of the public latest-release page; sends nothing but a User-Agent
    let request = ureq::get(LATEST_RELEASE_URL).header("User-Agent", &user_agent);
    // Stop at the redirect: its Location names the tag, and following it would
    // download the whole release page.
    let request = http::global_timeout(request, HTTP_TIMEOUT)
        .config()
        .max_redirects(0)
        .build();
    let response = request.call().ok()?;
    let location = response.headers().get("location")?.to_str().ok()?;
    tag_from_location(location)
}

// ── Notices ───────────────────────────────────────────────────

/// The notice for a human at a terminal (`rtk --version`, `rtk gain`): a newer
/// release, shown whenever one is known, or that rtk updated itself, shown
/// once. `None` unless stderr is a terminal: an agent runs these through a
/// shell, and its tool hands stderr to the model.
pub fn terminal_notice() -> Option<String> {
    use std::io::IsTerminal;
    if !std::io::stderr().is_terminal() || disabled_by_env() {
        return None;
    }
    let path = state_path()?;
    let state = load_state(&path);
    let current = env!("CARGO_PKG_VERSION");
    let news = state.news(current)?;
    if disabled() {
        return None;
    }
    match news {
        News::Installed => clear_installed(&path).then(|| installed_text(current)),
        News::Available(latest) => Some(notice_text(
            latest,
            current,
            upgrade_command(&current_exe_path(), cfg!(windows)).as_deref(),
        )),
    }
}

/// How a hook notice is recorded as shown.
#[derive(Debug, PartialEq, Eq)]
enum Shown {
    /// This release was announced.
    Announced(String),
    /// The user was told rtk updated itself.
    Installed,
}

/// A notice waiting for an agent's UI.
#[derive(Debug, PartialEq, Eq)]
pub struct HookNotice {
    text: String,
    shown: Shown,
}

fn hook_notice(state: &State, current: &str, exe: &str, windows: bool) -> Option<HookNotice> {
    match state.news(current)? {
        News::Installed => Some(HookNotice {
            text: installed_text(current),
            shown: Shown::Installed,
        }),
        News::Available(latest) if state.announced == latest => None,
        News::Available(latest) => Some(HookNotice {
            text: notice_text(latest, current, upgrade_command(exe, windows).as_deref()),
            shown: Shown::Announced(latest.to_string()),
        }),
    }
}

/// The notice for an agent's UI: a release not announced through an agent yet,
/// or that rtk updated itself. Hooks run on every tool call, so the path with
/// nothing to say is one small file read.
pub fn pending_hook_notice() -> Option<HookNotice> {
    if disabled_by_env() {
        return None;
    }
    let state = load_state(&state_path()?);
    let notice = hook_notice(
        &state,
        env!("CARGO_PKG_VERSION"),
        &current_exe_path(),
        cfg!(windows),
    )?;
    (!disabled()).then_some(notice)
}

/// The pending notice for an agent's UI, recorded as shown so no agent shows
/// it again. `None` when there is nothing to say, or when the record could not
/// be written: the caller shows only what this returns.
pub fn take_hook_notice() -> Option<String> {
    let notice = pending_hook_notice()?;
    let path = state_path()?;
    let recorded = match &notice.shown {
        Shown::Announced(version) => record_announced(&path, version),
        Shown::Installed => clear_installed(&path),
    };
    recorded.then_some(notice.text)
}

/// Forgets the automatic install once the user was told. Returns whether that
/// was recorded; without it the caller says nothing, or it would say so again
/// on every command.
fn clear_installed(path: &Path) -> bool {
    let mut state = load_state(path);
    state.installed.clear();
    save_state(path, &state)
}

fn record_announced(path: &Path, version: &str) -> bool {
    let mut state = load_state(path);
    state.announced = version.to_string();
    save_state(path, &state)
}

/// Puts the pending notice in a hook's JSON answer under `field`, and records it
/// as announced. `field` must be one the agent shows the user and keeps from the
/// model; a string already there (Vibe's rewrite line) keeps its text, and the
/// notice goes on a line of its own. Returns whether a notice was added.
pub fn attach_hook_notice(answer: &mut serde_json::Value, field: &str) -> bool {
    let Some(object) = answer.as_object_mut() else {
        return false;
    };
    let Some(notice) = take_hook_notice() else {
        return false;
    };
    let text = match object.get(field).and_then(serde_json::Value::as_str) {
        Some(existing) if !existing.is_empty() => format!("{existing}\n{notice}"),
        _ => notice,
    };
    object.insert(field.to_string(), serde_json::Value::String(text));
    true
}

/// [`attach_hook_notice`] for an answer already serialized; returns it unchanged
/// when there is nothing to announce or it is not a JSON object.
pub fn attach_hook_notice_to_text(answer: String, field: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&answer) else {
        return answer;
    };
    if attach_hook_notice(&mut value, field) {
        value.to_string()
    } else {
        answer
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_parse_with_or_without_v_and_suffix() {
        assert_eq!(parse_version("v0.50.0"), Some((0, 50, 0)));
        assert_eq!(parse_version("0.50.1"), Some((0, 50, 1)));
        assert_eq!(parse_version("v1.2.3-rc.1"), Some((1, 2, 3)));
        assert_eq!(parse_version("1.2.3+build"), Some((1, 2, 3)));
        assert_eq!(parse_version(""), None);
        assert_eq!(parse_version("v1.2"), None);
        assert_eq!(parse_version("v1.2.3.4"), None);
        assert_eq!(parse_version("latest"), None);
    }

    #[test]
    fn only_a_later_parsable_release_is_newer() {
        assert!(is_newer("v0.50.0", "0.49.9"));
        assert!(is_newer("v1.0.0", "0.99.99"));
        assert!(is_newer("v0.49.10", "0.49.9"));
        assert!(!is_newer("v0.49.0", "0.49.0"));
        assert!(!is_newer("v0.48.0", "0.49.0"));
        assert!(!is_newer("", "0.49.0"));
        assert!(!is_newer("garbage", "0.49.0"));
    }

    #[test]
    fn the_tag_comes_from_the_redirect_target() {
        assert_eq!(
            tag_from_location("https://github.com/rtk-ai/rtk/releases/tag/v0.50.0").as_deref(),
            Some("v0.50.0")
        );
        assert_eq!(
            tag_from_location("/rtk-ai/rtk/releases/tag/v0.50.0?x=1").as_deref(),
            Some("v0.50.0")
        );
        // No release yet: GitHub redirects to the release list.
        assert_eq!(
            tag_from_location("https://github.com/rtk-ai/rtk/releases"),
            None
        );
        // The tag goes into a download address: nothing but a plain one.
        assert_eq!(
            tag_from_location("https://github.com/rtk-ai/rtk/releases/tag/v0.50.0-a%2Fb"),
            None
        );
        assert_eq!(
            tag_from_location("https://github.com/rtk-ai/rtk/releases/tag/nightly"),
            None
        );
    }

    #[test]
    fn a_check_is_due_daily_and_a_failed_one_waits_before_retrying() {
        let day = CHECK_INTERVAL_SECS;
        let fresh = State {
            checked_at: 10 * day,
            ..State::default()
        };
        assert!(!fresh.check_due(10 * day + 1));
        assert!(fresh.check_due(11 * day));

        let failed = State {
            checked_at: 0,
            attempted_at: 10 * day,
            ..State::default()
        };
        assert!(!failed.check_due(10 * day + RETRY_AFTER_FAILURE_SECS - 1));
        assert!(failed.check_due(10 * day + RETRY_AFTER_FAILURE_SECS));

        assert!(State::default().check_due(now_secs()));
    }

    #[test]
    fn upgrade_command_follows_the_install_location() {
        assert_eq!(
            upgrade_command("/opt/homebrew/Cellar/rtk/0.49.0/bin/rtk", false).as_deref(),
            Some("brew upgrade rtk")
        );
        assert_eq!(
            upgrade_command(
                "/home/linuxbrew/.linuxbrew/Cellar/rtk-oss/0.49.0/bin/rtk",
                false
            )
            .as_deref(),
            Some("brew upgrade rtk-oss")
        );
        assert_eq!(
            upgrade_command(
                r"C:\Users\me\AppData\Local\Microsoft\WinGet\Packages\rtk-ai.rtk_x\rtk.exe",
                true
            )
            .as_deref(),
            Some("winget upgrade rtk-ai.rtk")
        );
        let cargo = upgrade_command("/home/me/.cargo/bin/rtk", false).expect("cargo install");
        assert!(cargo.starts_with("cargo install --git https://github.com/rtk-ai/rtk"));
        // A build tree is rebuilt, a system package belongs to its manager:
        // the path names no command for either.
        assert_eq!(upgrade_command("/src/rtk/target/release/rtk", false), None);
        assert_eq!(upgrade_command("/usr/bin/rtk", false), None);
        assert_eq!(upgrade_command("", false), None);
    }

    #[test]
    fn a_binary_nothing_else_owns_upgrades_with_rtk_update_except_on_windows() {
        assert_eq!(
            upgrade_command("/home/me/.local/bin/rtk", false).as_deref(),
            Some("rtk update")
        );
        assert_eq!(
            upgrade_command("/usr/local/bin/rtk", false).as_deref(),
            Some("rtk update")
        );
        let script =
            upgrade_command(r"C:\Users\me\.local\bin\rtk.exe", true).expect("install script");
        assert!(script.contains("install.sh"));
        assert_eq!(upgrade_command(r"C:\tools\rtk.exe", true), None);
    }

    #[test]
    fn the_notice_names_both_versions_and_how_to_upgrade() {
        assert_eq!(
            notice_text("v0.50.0", "0.49.0", Some("brew upgrade rtk")),
            "[rtk] v0.50.0 is out (you have 0.49.0). Upgrade: brew upgrade rtk"
        );
        assert_eq!(
            notice_text("v0.50.0", "0.49.0", None),
            format!("[rtk] v0.50.0 is out (you have 0.49.0). See {RELEASES_URL}")
        );
    }

    #[test]
    fn state_round_trips_and_tolerates_missing_or_garbled_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rtk").join(STATE_FILE);
        assert_eq!(load_state(&path), State::default());

        let state = State {
            latest: "v0.50.0".into(),
            checked_at: 1,
            attempted_at: 2,
            announced: "v0.49.0".into(),
            installed: "v0.50.0".into(),
            install_failed: "v0.51.0".into(),
            install_error: "no space left".into(),
        };
        save_state(&path, &state);
        assert_eq!(load_state(&path), state);

        std::fs::write(&path, "{not json").expect("write");
        assert_eq!(load_state(&path), State::default());
        // Fields added later default instead of discarding the file.
        std::fs::write(&path, r#"{"latest":"v0.50.0"}"#).expect("write");
        assert_eq!(load_state(&path).latest, "v0.50.0");
    }

    /// A state path nothing can be written at, on every platform: its parent
    /// directory would have to be created under a regular file.
    fn unwritable_state_path(dir: &Path) -> PathBuf {
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, "").expect("write blocker");
        blocker.join("rtk").join(STATE_FILE)
    }

    #[test]
    fn an_attempt_is_claimed_only_when_it_is_recorded() {
        let dir = tempfile::tempdir().expect("tempdir");
        let now = now_secs();

        let path = dir.path().join("rtk").join(STATE_FILE);
        assert!(claim_attempt(&path, now));
        assert!(!load_state(&path).check_due(now));

        // Nothing recorded means every later command would find a check due:
        // no claim, so the caller starts none.
        let unwritable = unwritable_state_path(dir.path());
        assert!(!claim_attempt(&unwritable, now));
    }

    #[test]
    fn a_release_is_announced_only_when_that_is_recorded() {
        let dir = tempfile::tempdir().expect("tempdir");

        let path = dir.path().join("rtk").join(STATE_FILE);
        assert!(record_announced(&path, "v0.50.0"));
        assert_eq!(load_state(&path).announced, "v0.50.0");

        // Nothing recorded means every later hook call would announce it again.
        let unwritable = unwritable_state_path(dir.path());
        assert!(!record_announced(&unwritable, "v0.50.0"));
    }

    #[test]
    fn the_binary_an_automatic_install_produced_says_so_before_anything_else() {
        let state = State {
            latest: "v0.51.0".into(),
            installed: "v0.50.0".into(),
            ..State::default()
        };
        assert_eq!(state.news("0.50.0"), Some(News::Installed));
        // Another version is running: the record is a leftover.
        assert_eq!(state.news("0.49.0"), Some(News::Available("v0.51.0")));
        assert_eq!(state.news("0.51.0"), None);
        assert_eq!(State::default().news("0.50.0"), None);
    }

    #[test]
    fn an_agent_is_told_of_a_release_once_and_of_an_install_until_recorded() {
        let exe = "/home/me/.local/bin/rtk";
        let mut state = State {
            latest: "v0.50.0".into(),
            ..State::default()
        };
        assert_eq!(
            hook_notice(&state, "0.49.0", exe, false),
            Some(HookNotice {
                text: "[rtk] v0.50.0 is out (you have 0.49.0). Upgrade: rtk update".into(),
                shown: Shown::Announced("v0.50.0".into()),
            })
        );
        state.announced = "v0.50.0".into();
        assert_eq!(hook_notice(&state, "0.49.0", exe, false), None);

        state.installed = "v0.50.0".into();
        let told = hook_notice(&state, "0.50.0", exe, false).expect("installed");
        assert_eq!(told.shown, Shown::Installed);
        assert_eq!(
            told.text,
            format!(
                "[rtk] updated itself to v0.50.0 ([updates] install = true). What's new: {RELEASES_URL}/tag/v0.50.0"
            )
        );
    }

    #[test]
    fn the_automatic_install_needs_a_newer_release_it_may_replace_and_has_not_failed_on() {
        let state = State::default();
        assert!(should_install(&state, "v0.50.0", "0.49.0", None));
        assert!(!should_install(&state, "v0.49.0", "0.49.0", None));
        assert!(!should_install(&state, "v0.48.0", "0.49.0", None));
        assert!(!should_install(
            &state,
            "v0.50.0",
            "0.49.0",
            Some("Homebrew installed it")
        ));

        let failed = State {
            install_failed: "v0.50.0".into(),
            ..State::default()
        };
        assert!(!should_install(&failed, "v0.50.0", "0.49.0", None));
        // A later release gets its own try.
        assert!(should_install(&failed, "v0.51.0", "0.49.0", None));
    }

    #[test]
    fn an_install_is_recorded_as_done_or_as_failed_with_its_reason() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rtk").join(STATE_FILE);

        let failed = Err(anyhow::anyhow!("{}", "x".repeat(1000)));
        assert!(record_install(&path, "v0.50.0", &failed, true));
        let state = load_state(&path);
        assert_eq!(state.install_failed, "v0.50.0");
        assert_eq!(state.install_error.chars().count(), MAX_ERROR_CHARS);
        assert_eq!(state.installed, "");

        assert!(record_install(&path, "v0.50.0", &Ok(()), true));
        let state = load_state(&path);
        assert_eq!(state.installed, "v0.50.0");
        assert_eq!(state.install_failed, "");
        assert_eq!(state.install_error, "");

        // `rtk update` by hand: the user watched it, nothing to announce.
        assert!(record_install(&path, "v0.51.0", &Ok(()), false));
        assert_eq!(load_state(&path).installed, "");

        let unwritable = unwritable_state_path(dir.path());
        assert!(!record_install(&unwritable, "v0.50.0", &Ok(()), true));
    }

    #[test]
    fn an_install_is_forgotten_only_when_that_is_recorded() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rtk").join(STATE_FILE);
        assert!(record_install(&path, "v0.50.0", &Ok(()), true));

        assert!(clear_installed(&path));
        assert_eq!(load_state(&path).installed, "");

        // Nothing recorded means every later command would say it again.
        let unwritable = unwritable_state_path(dir.path());
        assert!(!clear_installed(&unwritable));
    }

    #[test]
    fn a_long_error_is_cut_on_a_character_boundary() {
        assert_eq!(clip("short".to_string()), "short");
        let cut = clip("é".repeat(MAX_ERROR_CHARS + 50));
        assert_eq!(cut.chars().count(), MAX_ERROR_CHARS);
    }

    #[test]
    fn only_a_release_newer_than_this_binary_is_reported() {
        let current = env!("CARGO_PKG_VERSION");
        let newer = State {
            latest: "v999.0.0".into(),
            ..State::default()
        };
        assert_eq!(newer.newer_release(current), Some("v999.0.0"));
        let same = State {
            latest: format!("v{current}"),
            ..State::default()
        };
        assert_eq!(same.newer_release(current), None);
    }
}
