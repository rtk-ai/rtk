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
//! Off with `RTK_NO_UPDATE_CHECK=1`, `[updates] check = false` in config.toml, or
//! under CI. Off means no request and no notice.

use crate::core::{config, http, user_dirs, user_env, utils};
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

/// The tag a `/releases/latest` redirect points to
/// (`https://github.com/rtk-ai/rtk/releases/tag/v0.50.0` → `v0.50.0`).
fn tag_from_location(location: &str) -> Option<String> {
    let (_, rest) = location.split_once("/releases/tag/")?;
    let tag = rest.split(['?', '#', '/']).next()?;
    parse_version(tag).map(|_| tag.to_string())
}

// ── Upgrade command ───────────────────────────────────────────

/// The command that upgrades the rtk at `exe`, judged by where it is installed;
/// `None` when the path says nothing about how it got there.
fn upgrade_command(exe: &str) -> Option<String> {
    let path = exe.replace('\\', "/");
    if let Some((_, rest)) = path.split_once("/Cellar/") {
        // The formula is the directory under Cellar: `rtk`, or `rtk-oss`.
        let formula = rest.split('/').next().filter(|f| !f.is_empty())?;
        return Some(format!("brew upgrade {formula}"));
    }
    if path.contains("/WinGet/") {
        return Some("winget upgrade rtk-ai.rtk".to_string());
    }
    if path.contains("/.cargo/bin/") {
        let edition = if cfg!(feature = "engine") {
            ""
        } else {
            " --no-default-features"
        };
        return Some(format!(
            "cargo install --git https://github.com/rtk-ai/rtk --branch master rtk{edition}"
        ));
    }
    if path.contains("/.local/bin/") {
        let edition = if cfg!(feature = "engine") {
            ""
        } else {
            "RTK_EDITION=oss "
        };
        return Some(format!(
            "curl -fsSL https://raw.githubusercontent.com/rtk-ai/rtk/refs/heads/master/install.sh | {edition}sh"
        ));
    }
    None
}

/// The notice for `latest`: `[rtk] v0.50.0 is out (you have 0.49.0). Upgrade: …`.
fn notice_text(latest: &str, current: &str, upgrade: Option<&str>) -> String {
    let how = match upgrade {
        Some(cmd) => format!("Upgrade: {cmd}"),
        None => format!("See {RELEASES_URL}"),
    };
    format!("[rtk] {latest} is out (you have {current}). {how}")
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
    state.latest = tag;
    state.checked_at = now_secs();
    save_state(&path, &state);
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

/// The notice for a human at a terminal (`rtk --version`, `rtk gain`), shown
/// whenever a newer release is known. `None` unless stderr is a terminal: an
/// agent runs these through a shell, and its tool hands stderr to the model.
pub fn terminal_notice() -> Option<String> {
    use std::io::IsTerminal;
    if !std::io::stderr().is_terminal() || disabled_by_env() {
        return None;
    }
    let state = load_state(&state_path()?);
    let current = env!("CARGO_PKG_VERSION");
    let latest = state.newer_release(current)?;
    if disabled() {
        return None;
    }
    Some(notice_text(
        latest,
        current,
        upgrade_command(&current_exe_path()).as_deref(),
    ))
}

/// The notice for an agent's UI, with the release it announces, when that
/// release has not been announced through an agent yet. Hooks run on every
/// tool call, so the path with nothing to say is one small file read.
pub fn pending_hook_notice() -> Option<(String, String)> {
    if disabled_by_env() {
        return None;
    }
    let state = load_state(&state_path()?);
    let current = env!("CARGO_PKG_VERSION");
    let latest = state.newer_release(current)?;
    if state.announced == latest || disabled() {
        return None;
    }
    let text = notice_text(
        latest,
        current,
        upgrade_command(&current_exe_path()).as_deref(),
    );
    Some((text, latest.to_string()))
}

/// The pending notice for an agent's UI, recorded as announced so no agent
/// shows that release again. `None` when there is nothing to announce, or when
/// the record could not be written: the caller shows only what this returns.
pub fn take_hook_notice() -> Option<String> {
    let (text, version) = pending_hook_notice()?;
    record_announced(&state_path()?, &version).then_some(text)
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
            upgrade_command("/opt/homebrew/Cellar/rtk/0.49.0/bin/rtk").as_deref(),
            Some("brew upgrade rtk")
        );
        assert_eq!(
            upgrade_command("/home/linuxbrew/.linuxbrew/Cellar/rtk-oss/0.49.0/bin/rtk").as_deref(),
            Some("brew upgrade rtk-oss")
        );
        assert_eq!(
            upgrade_command(
                r"C:\Users\me\AppData\Local\Microsoft\WinGet\Packages\rtk-ai.rtk_x\rtk.exe"
            )
            .as_deref(),
            Some("winget upgrade rtk-ai.rtk")
        );
        let cargo = upgrade_command("/home/me/.cargo/bin/rtk").expect("cargo install");
        assert!(cargo.starts_with("cargo install --git https://github.com/rtk-ai/rtk"));
        let script = upgrade_command("/home/me/.local/bin/rtk").expect("install script");
        assert!(script.contains("install.sh"));
        assert_eq!(upgrade_command("/usr/bin/rtk"), None);
        assert_eq!(upgrade_command(""), None);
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
