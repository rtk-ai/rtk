//! What rtk does about newer releases: `available` tells the person one is out,
//! and the rest installs it, opt-in, for an rtk that came from the install
//! script. `rtk init` asks once and the answer is kept in rtk's data folder on
//! this computer, never asked again. An ordinary rtk command starts the check
//! about once a day as a detached process and moves on: nothing waits on it and
//! no system service is installed. After a yes, the check also reads the signed
//! feed and, when a release is due, replaces the binary and keeps the previous one
//! for `rtk auto-update rollback`. Where rtk cannot write its data folder, as in
//! an agent's sandbox, no check starts.
//! Package-manager installs are left to their package manager.

pub mod available;
pub mod feed;
pub mod install;

use crate::core::{config, http, user_dirs, user_env};
use anyhow::{Context, Result};
use feed::{Decision, Version};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const DISABLE_ENV: &str = "RTK_NO_AUTO_UPDATE";
pub const DOCS: &str =
    "https://github.com/rtk-ai/rtk/blob/master/docs/guide/resources/auto-update.md";
const FEED_URL: &str = "https://github.com/rtk-ai/rtk/releases/latest/download/update.json";
const SIGNATURE_URL: &str =
    "https://github.com/rtk-ai/rtk/releases/latest/download/update.json.minisig";
const RELEASES: &str = "https://github.com/rtk-ai/rtk/releases/download";
const MAX_FEED: u64 = 256 * 1024;
const MAX_SIGNATURE: u64 = 4 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);
const FAILURES_BEFORE_NOTICE: u32 = 3;
const HOUR: u64 = 60 * 60;
const CHECK_EVERY: u64 = 24 * HOUR;
const RETRY_AFTER_FAILURE: u64 = 6 * HOUR;
const RETRY_OUT_OF_REACH: u64 = HOUR;
const OUT_OF_REACH_BEFORE_NOTICE: u64 = 14 * 24 * HOUR;
const STATE_LOCK_TRIES: u32 = 100;
const STATE_LOCK_PAUSE: Duration = Duration::from_millis(20);

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_at: Option<String>,
    #[serde(default)]
    pub last_serial: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<String>,
    #[serde(default)]
    pub next_check: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out_of_reach_since: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_check: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_result: Option<String>,
    #[serde(default)]
    pub failures: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub announced: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Source {
    Managed(PathBuf),
    Package {
        manager: &'static str,
        update: &'static str,
    },
    ReadOnly(PathBuf),
    Unsupported(&'static str),
}

pub struct Remote<'a> {
    pub feed: &'a str,
    pub signature: &'a str,
    pub releases: &'a str,
}

const REMOTE: Remote = Remote {
    feed: FEED_URL,
    signature: SIGNATURE_URL,
    releases: RELEASES,
};

fn dir() -> Option<PathBuf> {
    user_dirs::data().map(|d| d.join("auto-update"))
}

fn state_path() -> Option<PathBuf> {
    dir().map(|d| d.join("state.json"))
}

pub fn kept_binary() -> Option<PathBuf> {
    dir().map(|d| d.join("rtk.previous"))
}

pub fn load_state() -> State {
    state_path()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_state(state: &State) -> Result<()> {
    let path = state_path().context("could not resolve rtk's data folder")?;
    let folder = path.parent().context("rtk's data folder has no parent")?;
    let text = serde_json::to_string_pretty(state).context("encode the update state")?;
    let mut tmp = tempfile::NamedTempFile::new_in(folder)
        .with_context(|| format!("write in {}", folder.display()))?;
    std::io::Write::write_all(&mut tmp, text.as_bytes())
        .with_context(|| format!("write {}", path.display()))?;
    tmp.persist(&path)
        .with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

fn lock_file(name: &str) -> Result<std::fs::File> {
    let folder = dir().context("could not resolve rtk's data folder")?;
    std::fs::create_dir_all(&folder).with_context(|| format!("create {}", folder.display()))?;
    let path = folder.join(name);
    std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))
}

fn update_state(change: impl FnOnce(&mut State)) -> Result<()> {
    let lock = lock_file("state.lock")?;
    let mut tries = 0;
    while lock.try_lock().is_err() {
        tries += 1;
        if tries == STATE_LOCK_TRIES {
            anyhow::bail!("another rtk is holding the update state");
        }
        std::thread::sleep(STATE_LOCK_PAUSE);
    }
    let mut state = load_state();
    change(&mut state);
    save_state(&state)
}

fn try_update_state<T>(change: impl FnOnce(&mut State) -> Option<T>) -> Option<T> {
    let lock = lock_file("state.lock").ok()?;
    lock.try_lock().ok()?;
    let mut state = load_state();
    let changed = change(&mut state)?;
    save_state(&state).ok()?;
    Some(changed)
}

fn installs(state: &State) -> bool {
    state.enabled == Some(true) && turned_off_by_setting().is_none()
}

pub fn turned_off_by_setting() -> Option<String> {
    if user_env::var(DISABLE_ENV).is_some_and(|v| !v.is_empty() && v != "0") {
        return Some(DISABLE_ENV.to_string());
    }
    config::Config::load()
        .ok()
        .filter(|c| c.update.auto == Some(false))
        .map(|_| "`[update] auto = false` in config.toml".to_string())
        .or_else(available::checks_turned_off)
}

pub fn current_version() -> Option<Version> {
    Version::parse(env!("CARGO_PKG_VERSION"))
}

pub fn asset() -> Option<String> {
    let target = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "aarch64-apple-darwin"
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        "x86_64-apple-darwin"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "aarch64-unknown-linux-musl"
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        "x86_64-unknown-linux-musl"
    } else {
        return None;
    };
    let edition = if cfg!(feature = "engine") {
        "rtk"
    } else {
        "rtk-oss"
    };
    Some(format!("{edition}-{target}.tar.gz"))
}

fn proxy_asset() -> Option<&'static str> {
    #[cfg(feature = "engine")]
    {
        crate::core::proxy_download::asset()
    }
    #[cfg(not(feature = "engine"))]
    {
        None
    }
}

pub fn source() -> Source {
    if !cfg!(any(target_os = "macos", target_os = "linux")) {
        return Source::Unsupported("automatic updates are available on macOS and Linux only");
    }
    match std::env::current_exe().and_then(|p| p.canonicalize()) {
        Ok(path) => classify(&path, owned_and_writable),
        Err(_) => Source::Unsupported("rtk could not find its own binary"),
    }
}

fn classify(path: &Path, writable: impl Fn(&Path) -> bool) -> Source {
    let text = path.to_string_lossy();
    let homebrew_formula = if cfg!(feature = "engine") {
        "brew upgrade rtk"
    } else {
        "brew upgrade rtk-oss"
    };
    let package = |manager, update| Source::Package { manager, update };
    if ["/Cellar/", "/homebrew/", "/linuxbrew/"]
        .iter()
        .any(|p| text.contains(p))
    {
        return package("Homebrew", homebrew_formula);
    }
    if text.contains("/.cargo/bin/") {
        return package("cargo", "run your `cargo install` command again");
    }
    if text.starts_with("/nix/") {
        return package("Nix", "update it through Nix");
    }
    if ["/usr/", "/bin/", "/sbin/", "/opt/", "/snap/"]
        .iter()
        .any(|p| text.starts_with(p))
    {
        return package(
            "a system package or an administrator",
            "update it with your package manager",
        );
    }
    if writable(path) {
        Source::Managed(path.to_path_buf())
    } else {
        Source::ReadOnly(path.to_path_buf())
    }
}

#[cfg(unix)]
fn owned_and_writable(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let uid = rustix::process::getuid().as_raw();
    let owned = |p: &Path, need_dir: bool| {
        std::fs::metadata(p)
            .is_ok_and(|m| m.uid() == uid && m.mode() & 0o200 != 0 && m.is_dir() == need_dir)
    };
    owned(path, false) && path.parent().is_some_and(|dir| owned(dir, true))
}

#[cfg(not(unix))]
fn owned_and_writable(_path: &Path) -> bool {
    false
}

pub fn availability() -> std::result::Result<PathBuf, String> {
    if feed::compiled_keys().is_empty() {
        return Err("this build of rtk carries no update key".to_string());
    }
    if current_version().is_none() {
        return Err(format!(
            "rtk {} is a development or pre-release build",
            env!("CARGO_PKG_VERSION")
        ));
    }
    if asset().is_none() {
        return Err("no rtk release is published for this computer".to_string());
    }
    match source() {
        Source::Managed(path) => Ok(path),
        Source::Package { manager, update } => {
            Err(format!("rtk was installed with {manager}: {update}"))
        }
        Source::ReadOnly(path) => Err(format!(
            "rtk cannot replace {} (not owned or not writable by you)",
            path.display()
        )),
        Source::Unsupported(why) => Err(why.to_string()),
    }
}

pub fn now_text() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

pub fn record_choice(enabled: bool) -> Result<()> {
    update_state(|state| {
        state.enabled = Some(enabled);
        state.answered_at = Some(now_text());
        state.next_check = 0;
        state.failures = 0;
        state.out_of_reach_since = None;
    })
}

fn now_secs() -> u64 {
    u64::try_from(chrono::Utc::now().timestamp()).unwrap_or_default()
}

fn due(state: &State, now: u64) -> bool {
    now >= state.next_check || state.next_check - now > CHECK_EVERY
}

pub fn start_if_due() {
    let now = now_secs();
    let state = load_state();
    if due(&state, now) && (installs(&state) || available::on()) && claim(now) {
        let _ = spawn_detached();
    }
}

fn claim(now: u64) -> bool {
    try_update_state(|state| due(state, now).then(|| state.next_check = now + RETRY_OUT_OF_REACH))
        .is_some()
}

fn spawn_detached() -> Result<()> {
    use std::process::Stdio;
    let exe = std::env::current_exe().context("find the rtk binary")?;
    let mut command = crate::core::process::command_for(&exe)?;
    command
        .args(["auto-update", "run"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(folder) = dir() {
        command.current_dir(folder);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command.spawn().map(drop).context("start the update check")
}

pub fn run() -> Result<String> {
    let tells = available::on();
    if !tells && !installs(&load_state()) {
        return Ok(match turned_off_by_setting() {
            Some(why) => format!("update checks are turned off by {why}"),
            None => "automatic updates are off; nothing to do".to_string(),
        });
    }
    let lock = lock_file("run.lock")?;
    if lock.try_lock().is_err() {
        return Ok("another update check is running".to_string());
    }
    let mut state = load_state();
    let seen = tells.then(|| look(&mut state, available::LATEST));
    let outcome = if installs(&state) {
        let outcome = availability()
            .map_err(anyhow::Error::msg)
            .and_then(|binary| check(&binary, &feed::compiled_keys(), &REMOTE, &mut state));
        record(&mut state, &outcome, now_secs());
        outcome
    } else {
        let outcome = seen.unwrap_or_else(|| Ok("nothing to do".to_string()));
        record_look(&mut state, &outcome, now_secs());
        outcome
    };
    update_state(|latest| merge_check(latest, state))?;
    outcome
}

fn look(state: &mut State, url: &str) -> Result<String> {
    state.latest = Some(available::latest_release(url)?.to_string());
    Ok(match available::newer(state) {
        Some(version) => format!("rtk {version} is out"),
        None => format!("rtk {} is up to date", env!("CARGO_PKG_VERSION")),
    })
}

fn record_look(state: &mut State, outcome: &Result<String>, now: u64) {
    state.last_check = Some(now_text());
    let (result, wait) = match outcome {
        Ok(line) => (line.clone(), CHECK_EVERY),
        Err(e) => (format!("failed: {e:#}"), RETRY_AFTER_FAILURE),
    };
    state.last_result = Some(result);
    state.next_check = now + wait;
}

fn merge_check(latest: &mut State, checked: State) {
    latest.last_serial = latest.last_serial.max(checked.last_serial);
    latest.last_check = checked.last_check;
    latest.last_result = checked.last_result;
    latest.next_check = checked.next_check;
    latest.failures = checked.failures;
    latest.out_of_reach_since = checked.out_of_reach_since;
    if checked.notice.is_some() {
        latest.notice = checked.notice;
    }
    if checked.latest.is_some() {
        latest.latest = checked.latest;
    }
}

pub fn check(
    binary: &Path,
    keys: &[minisign_verify::PublicKey],
    remote: &Remote,
    state: &mut State,
) -> Result<String> {
    let current = current_version().context("this rtk has no release version")?;
    let asset = asset().context("no rtk release is published for this computer")?;
    check_at(binary, keys, remote, state, current, &asset, now_secs())
}

fn check_at(
    binary: &Path,
    keys: &[minisign_verify::PublicKey],
    remote: &Remote,
    state: &mut State,
    current: Version,
    asset: &str,
    now: u64,
) -> Result<String> {
    let (feed_text, signature) = match fetch(remote.feed, MAX_FEED)
        .and_then(|feed| Ok((feed, fetch(remote.signature, MAX_SIGNATURE)?)))
    {
        Ok(pair) => pair,
        Err(e) if http::is_not_found(&e) => {
            return Ok(format!(
                "the latest release has no signed update feed yet; rtk {current} stays"
            ));
        }
        Err(e) => return Err(e),
    };
    let feed = feed::verify(feed_text.as_bytes(), &signature, keys)?;
    let decision = feed::decide(
        &feed,
        &feed::Inputs {
            current,
            asset,
            proxy_asset: proxy_asset(),
            last_serial: state.last_serial,
            skipped: &state.skipped,
            now,
        },
    )?;
    state.last_serial = state.last_serial.max(feed.serial);
    match decision {
        Decision::UpToDate => Ok(format!("rtk {current} is up to date")),
        Decision::Wait { version, ready_at } => Ok(format!(
            "rtk {version} is out; it installs from {}",
            day(ready_at)
        )),
        Decision::Install(candidate) => {
            let keep = kept_binary().context("could not resolve rtk's data folder")?;
            install::install(
                binary,
                &install::Release {
                    base: remote.releases,
                    version: candidate.version,
                    asset,
                    sha256: &candidate.sha256,
                },
                &keep,
            )?;
            let proxy = update_proxy(&candidate);
            state.notice = Some(format!(
                "rtk updated itself from {current} to {}{proxy}. Undo: rtk auto-update rollback · turn off: rtk auto-update off",
                candidate.version
            ));
            Ok(format!(
                "updated rtk {current} to {}{proxy}",
                candidate.version
            ))
        }
    }
}

#[cfg(feature = "engine")]
fn update_proxy(candidate: &feed::Candidate) -> String {
    use crate::core::proxy_download;
    if !proxy_download::managed_binary().is_some_and(|p| p.is_file()) {
        return String::new();
    }
    let Some(sha256) = candidate.proxy_sha256.as_deref() else {
        return "; rtk-proxy is not in the feed, `rtk init -g` offers to update it".to_string();
    };
    match proxy_download::install_signed(&candidate.version.to_string(), sha256) {
        Ok(_) => "; rtk-proxy updated, it switches when the daemon next starts".to_string(),
        Err(e) => format!("; rtk-proxy not updated: {e:#}"),
    }
}

#[cfg(not(feature = "engine"))]
fn update_proxy(_candidate: &feed::Candidate) -> String {
    String::new()
}

fn fetch(url: &str, limit: u64) -> Result<String> {
    let mut response = http::get_within(url, FETCH_TIMEOUT)?;
    http::read_text_lossy(&mut response, limit).with_context(|| format!("read {url}"))
}

fn day(timestamp: u64) -> String {
    i64::try_from(timestamp)
        .ok()
        .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| timestamp.to_string())
}

fn record(state: &mut State, outcome: &Result<String>, now: u64) {
    state.last_check = Some(now_text());
    let error = match outcome {
        Ok(line) => {
            state.last_result = Some(line.clone());
            state.next_check = now + CHECK_EVERY;
            state.failures = 0;
            state.out_of_reach_since = None;
            return;
        }
        Err(e) => e,
    };
    state.last_result = Some(format!("failed: {error:#}"));
    if http::is_out_of_reach(error) {
        state.next_check = now + RETRY_OUT_OF_REACH;
        let since = *state.out_of_reach_since.get_or_insert(now);
        if now.saturating_sub(since) >= OUT_OF_REACH_BEFORE_NOTICE {
            state.out_of_reach_since = Some(now);
            state.notice = Some(format!(
                "rtk has not been able to check for updates since {}: {error:#}. See rtk auto-update status",
                day(since)
            ));
        }
        return;
    }
    state.next_check = now + RETRY_AFTER_FAILURE;
    state.failures = state.failures.saturating_add(1);
    if state.failures == FAILURES_BEFORE_NOTICE {
        state.notice = Some(format!(
            "rtk could not update itself {FAILURES_BEFORE_NOTICE} times in a row: {error:#}. See rtk auto-update status"
        ));
    }
}

pub fn rollback() -> Result<String> {
    let binary = availability().map_err(anyhow::Error::msg)?;
    let keep = kept_binary().context("could not resolve rtk's data folder")?;
    if !keep.is_file() {
        anyhow::bail!("no previous rtk is kept on this computer");
    }
    let lock = lock_file("run.lock")?;
    if lock.try_lock().is_err() {
        anyhow::bail!("an update is running; try again in a minute");
    }
    let current = env!("CARGO_PKG_VERSION");
    let restored = install::rollback(&binary, &keep)?;
    if restored.to_string() == current {
        return Ok(format!("rtk {restored} is already the previous version"));
    }
    update_state(|state| {
        if !state.skipped.iter().any(|v| v == current) {
            state.skipped.push(current.to_string());
        }
    })?;
    Ok(format!(
        "rtk {restored} is back; rtk {current} will not be installed again automatically"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_manager_installs_are_left_to_their_package_manager() {
        let writable = |_: &Path| true;
        for (path, manager) in [
            ("/opt/homebrew/Cellar/rtk/1.3.0/bin/rtk", "Homebrew"),
            ("/home/linuxbrew/.linuxbrew/bin/rtk", "Homebrew"),
            ("/Users/a/.cargo/bin/rtk", "cargo"),
            ("/nix/store/abc-rtk/bin/rtk", "Nix"),
            ("/usr/bin/rtk", "a system package or an administrator"),
            ("/opt/rtk/rtk", "a system package or an administrator"),
        ] {
            match classify(Path::new(path), writable) {
                Source::Package { manager: found, .. } => assert_eq!(found, manager, "{path}"),
                other => panic!("{path}: {other:?}"),
            }
        }
    }

    #[test]
    fn an_install_script_binary_the_user_owns_is_managed_by_rtk() {
        let path = Path::new("/Users/a/.local/bin/rtk");
        assert_eq!(
            classify(path, |_| true),
            Source::Managed(path.to_path_buf())
        );
        assert_eq!(
            classify(path, |_| false),
            Source::ReadOnly(path.to_path_buf())
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_binary_in_a_folder_the_user_owns_counts_as_writable() {
        let dir = crate::core::test_isolation::tempdir();
        let bin = dir.path().join("rtk");
        std::fs::write(&bin, "x").expect("write");
        assert!(owned_and_writable(&bin));
        assert!(!owned_and_writable(&dir.path().join("missing")));
    }

    #[test]
    fn the_asset_names_this_edition_and_computer() {
        let asset = asset().unwrap_or_default();
        if cfg!(any(target_os = "macos", target_os = "linux")) {
            let edition = if cfg!(feature = "engine") {
                "rtk-"
            } else {
                "rtk-oss-"
            };
            assert!(asset.starts_with(edition), "{asset}");
            assert!(asset.ends_with(".tar.gz"));
            assert!(!asset.contains("windows"));
        }
    }

    #[test]
    fn a_check_never_overwrites_a_choice_made_while_it_ran() {
        let checked = State {
            enabled: Some(true),
            last_serial: 9,
            last_check: Some("now".to_string()),
            last_result: Some("updated rtk 1.3.0 to 1.4.0".to_string()),
            notice: Some("rtk updated itself".to_string()),
            ..State::default()
        };
        let latest = State {
            enabled: Some(false),
            skipped: vec!["1.4.0".to_string()],
            last_serial: 4,
            ..State::default()
        };
        let mut saved = latest;
        merge_check(&mut saved, checked);
        assert_eq!(saved.enabled, Some(false));
        assert_eq!(saved.skipped, vec!["1.4.0".to_string()]);
        assert_eq!(saved.last_serial, 9);
        assert_eq!(
            saved.last_result.as_deref(),
            Some("updated rtk 1.3.0 to 1.4.0")
        );
        assert_eq!(saved.notice.as_deref(), Some("rtk updated itself"));
    }

    #[test]
    fn three_refused_checks_in_a_row_leave_one_notice() {
        let mut state = State::default();
        let failed: Result<String> = Err(anyhow::anyhow!("not signed by an RTK release key"));
        record(&mut state, &failed, 100);
        record(&mut state, &failed, 100);
        assert_eq!(state.notice, None);
        assert_eq!(state.next_check, 100 + RETRY_AFTER_FAILURE);
        record(&mut state, &failed, 100);
        assert!(
            state
                .notice
                .as_deref()
                .unwrap_or_default()
                .contains("3 times")
        );
        state.notice = None;
        record(&mut state, &failed, 100);
        assert_eq!(state.notice, None);
        record(&mut state, &Ok("rtk 1.3.0 is up to date".to_string()), 100);
        assert_eq!(state.failures, 0);
        assert_eq!(state.next_check, 100 + CHECK_EVERY);
    }

    #[test]
    fn being_offline_is_retried_soon_and_mentioned_only_after_two_weeks() {
        let mut state = State::default();
        let offline = || -> Result<String> {
            Err(anyhow::Error::new(ureq::Error::HostNotFound).context("GET feed"))
        };
        for hour in 0..200 {
            record(&mut state, &offline(), hour * HOUR);
        }
        assert_eq!(state.notice, None);
        assert_eq!(state.failures, 0);
        assert_eq!(state.next_check, 199 * HOUR + RETRY_OUT_OF_REACH);
        record(&mut state, &offline(), OUT_OF_REACH_BEFORE_NOTICE);
        assert!(state.notice.take().unwrap_or_default().contains("since"));
        record(&mut state, &offline(), OUT_OF_REACH_BEFORE_NOTICE + HOUR);
        assert_eq!(state.notice, None);
    }

    #[test]
    fn a_check_is_due_once_per_period_and_installs_only_after_a_yes() {
        let yes = State {
            enabled: Some(true),
            next_check: 1_000 * HOUR,
            ..State::default()
        };
        assert!(!due(&yes, 1_000 * HOUR - 1));
        assert!(due(&yes, 1_000 * HOUR));
        assert!(due(&yes, 10 * HOUR), "a clock set back does not freeze it");
        for enabled in [None, Some(false)] {
            assert!(!installs(&State {
                enabled,
                ..State::default()
            }));
        }
        crate::core::user_env::with_vars(&[(DISABLE_ENV, None)], || assert!(installs(&yes)));
        crate::core::user_env::with_vars(&[(DISABLE_ENV, Some("1"))], || assert!(!installs(&yes)));
    }

    #[test]
    fn only_one_command_claims_a_due_check() {
        let root = crate::core::test_isolation::tempdir();
        crate::core::test_isolation::with_root(root.path(), || {
            let claimed = (0..STATE_LOCK_TRIES).any(|_| {
                std::thread::sleep(STATE_LOCK_PAUSE);
                claim(now_secs())
            });
            assert!(claimed);
            assert!(!due(&load_state(), now_secs()));
            assert!(!claim(now_secs()));
        });
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_written_starts_no_check() {
        use std::os::unix::fs::PermissionsExt;
        if rustix::process::getuid().is_root() {
            return;
        }
        let root = crate::core::test_isolation::tempdir();
        crate::core::test_isolation::with_root(root.path(), || {
            record_choice(true).expect("saved");
            let folder = dir().expect("folder");
            let mode = |m| std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(m));
            mode(0o500).expect("read-only");
            let claimed = claim(now_secs());
            mode(0o700).expect("writable");
            assert!(!claimed);
            assert_eq!(load_state().next_check, 0);
        });
    }

    #[test]
    fn the_choice_is_kept_on_this_computer_and_read_back() {
        crate::core::test_isolation::with_root(
            crate::core::test_isolation::tempdir().path(),
            || {
                assert_eq!(load_state().enabled, None);
                record_choice(false).expect("saved");
                assert_eq!(load_state().enabled, Some(false));
                assert!(load_state().answered_at.is_some());
            },
        );
    }

    #[test]
    fn a_look_records_the_release_and_a_failed_one_stays_quiet() {
        let mut state = State::default();
        let (port, _server) = http::test_server::serve_once_with(
            "302 Found",
            "Location: https://github.com/rtk-ai/rtk/releases/tag/v999.0.0\r\n",
            "",
        );
        let outcome = look(&mut state, &format!("http://127.0.0.1:{port}/latest"));
        assert!(outcome.expect("a release").contains("rtk 999.0.0 is out"));
        assert_eq!(state.latest.as_deref(), Some("999.0.0"));
        for _ in 0..5 {
            record_look(&mut state, &Err(anyhow::anyhow!("offline")), 100);
        }
        assert_eq!(state.notice, None);
        assert_eq!(state.failures, 0);
        assert_eq!(state.next_check, 100 + RETRY_AFTER_FAILURE);
        record_look(&mut state, &Ok("up to date".to_string()), 100);
        assert_eq!(state.next_check, 100 + CHECK_EVERY);
    }

    #[test]
    fn the_environment_variable_turns_updates_off() {
        crate::core::user_env::with_vars(&[(DISABLE_ENV, Some("1"))], || {
            assert!(turned_off_by_setting().is_some_and(|why| why.contains(DISABLE_ENV)));
        });
        crate::core::user_env::with_vars(&[(DISABLE_ENV, Some("0"))], || {
            assert_eq!(turned_off_by_setting(), None);
        });
    }

    #[cfg(unix)]
    mod served {
        use super::super::install::testrelease::{archive, fake_rtk, sha};
        use super::super::*;
        use std::collections::HashMap;

        const ASSET: &str = "rtk-test.tar.gz";
        const DAY: u64 = 24 * 60 * 60;

        fn feed_text(sha256: &str, published_at: u64) -> String {
            format!(
                r#"{{"schema":1,"serial":42,"min_age_days":7,"releases":[{{"version":"1.4.0","published_at":{published_at},"assets":{{"{ASSET}":"{sha256}"}}}}]}}"#
            )
        }

        fn run_lab(published_days_ago: u64, sign_with: u8) -> (Result<String>, State, String) {
            let dir = crate::core::test_isolation::tempdir();
            crate::core::test_isolation::with_root(dir.path(), || {
                let bin_dir = dir.path().join("bin");
                std::fs::create_dir_all(&bin_dir).expect("bin");
                let binary = bin_dir.join("rtk");
                fake_rtk(&binary, "1.3.0");
                let bytes = archive(dir.path(), "1.4.0");
                let now = 1_000 * DAY;
                let feed_text = feed_text(&sha(&bytes), now - published_days_ago * DAY);
                let signature = feed::testkey::sign(sign_with, feed_text.as_bytes());
                let base = crate::core::http::test_server::serve_files(HashMap::from([
                    ("/update.json".to_string(), feed_text.into_bytes()),
                    ("/update.json.minisig".to_string(), signature.into_bytes()),
                    (format!("/v1.4.0/{ASSET}"), bytes),
                ]));
                let remote = Remote {
                    feed: &format!("{base}/update.json"),
                    signature: &format!("{base}/update.json.minisig"),
                    releases: &base,
                };
                let keys = feed::parse_keys(&feed::testkey::public_key(3));
                let mut state = State::default();
                let outcome = check_at(
                    &binary,
                    &keys,
                    &remote,
                    &mut state,
                    Version::parse("1.3.0").expect("version"),
                    ASSET,
                    now,
                );
                let version = install::version_of(&binary)
                    .map(|v| v.to_string())
                    .unwrap_or_default();
                (outcome, state, version)
            })
        }

        #[test]
        fn a_signed_release_past_its_wait_is_installed_and_announced() {
            let (outcome, state, version) = run_lab(8, 3);
            assert_eq!(outcome.expect("installed"), "updated rtk 1.3.0 to 1.4.0");
            assert_eq!(version, "1.4.0");
            assert_eq!(state.last_serial, 42);
            assert!(state.notice.unwrap_or_default().contains("rollback"));
        }

        #[test]
        fn a_release_inside_its_wait_is_left_alone() {
            let (outcome, state, version) = run_lab(2, 3);
            assert!(outcome.expect("checked").contains("rtk 1.4.0 is out"));
            assert_eq!(version, "1.3.0");
            assert_eq!(state.notice, None);
        }

        #[test]
        fn a_release_not_signed_yet_is_not_a_failure() {
            let dir = crate::core::test_isolation::tempdir();
            let base = crate::core::http::test_server::serve_files(HashMap::new());
            let remote = Remote {
                feed: &format!("{base}/update.json"),
                signature: &format!("{base}/update.json.minisig"),
                releases: &base,
            };
            let mut state = State::default();
            let outcome = check_at(
                &dir.path().join("rtk"),
                &feed::parse_keys(&feed::testkey::public_key(3)),
                &remote,
                &mut state,
                Version::parse("1.3.0").expect("version"),
                ASSET,
                DAY,
            );
            assert!(
                outcome
                    .expect("not a failure")
                    .contains("no signed update feed yet")
            );
        }

        #[test]
        fn a_feed_signed_by_another_key_installs_nothing() {
            let (outcome, state, version) = run_lab(8, 4);
            assert!(outcome.is_err());
            assert_eq!(version, "1.3.0");
            assert_eq!(state.last_serial, 0);
        }
    }
}
