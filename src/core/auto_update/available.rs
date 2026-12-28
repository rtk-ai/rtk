//! Tells the person, never the model, that a newer rtk is out. The daily
//! detached check reads the tag `/releases/latest` redirects to, whatever way
//! rtk was installed. The notice is printed after `rtk --version`, `rtk gain`
//! and `rtk init` when stderr is a terminal, and once per release through a
//! field an agent shows its user only (`hooks::hook_cmd`). An rtk that will
//! install the release by itself says nothing until it did, or until the release
//! has gone a week without a signed feed.

use super::feed::Version;
use super::{
    State, availability, current_version, left_unsigned, load_state, now_secs, try_update_state,
    turned_off_in_config,
};
use crate::core::{ask, http, user_env};
use anyhow::{Context, Result};
use std::path::Path;

pub const DISABLE_CHECK_ENV: &str = "RTK_NO_UPDATE_CHECK";
pub(super) const LATEST: &str = "https://github.com/rtk-ai/rtk/releases/latest";
const RELEASES_PAGE: &str = "https://github.com/rtk-ai/rtk/releases";
const INSTALL_SCRIPT: &str =
    "https://raw.githubusercontent.com/rtk-ai/rtk/refs/heads/master/install.sh";
const PUBLIC_PACKAGE: &str = "rtk";

pub fn checks_turned_off() -> Option<String> {
    if user_env::var(DISABLE_CHECK_ENV).is_some_and(|v| !v.is_empty() && v != "0") {
        return Some(DISABLE_CHECK_ENV.to_string());
    }
    turned_off_in_config("check", |update| update.check)
}

pub fn on() -> bool {
    env!("CARGO_PKG_NAME") == PUBLIC_PACKAGE
        && current_version().is_some()
        && !ask::in_ci()
        && !is_build_tree(&own_path())
        && checks_turned_off().is_none()
}

fn own_path() -> String {
    std::env::current_exe()
        .map(|exe| exe.canonicalize().unwrap_or(exe))
        .map(|exe| exe.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default()
}

fn is_build_tree(path: &str) -> bool {
    path.contains("/target/debug/") || path.contains("/target/release/")
}

pub(super) fn latest_release(url: &str) -> Result<Version> {
    let location = http::redirect_target(url, super::FETCH_TIMEOUT)?;
    version_in(&location).with_context(|| format!("{url} names no release"))
}

fn version_in(location: &str) -> Option<Version> {
    let (_, tag) = location.split_once("/releases/tag/")?;
    Version::parse(tag)
}

pub fn newer(state: &State) -> Option<Version> {
    newer_than(state, current_version()?)
}

pub(super) fn newer_than(state: &State, current: Version) -> Option<Version> {
    let latest = Version::parse(state.latest.as_deref()?)?;
    let rolled_back = state.skipped.contains(&latest.to_string());
    (latest > current && !rolled_back).then_some(latest)
}

fn same_major(latest: Version) -> bool {
    current_version().is_some_and(|current| current.major() == latest.major())
}

fn to_tell(state: &State) -> Option<Version> {
    let latest = newer(state)?;
    let installs_itself = same_major(latest)
        && super::installs(state)
        && availability().is_ok()
        && !left_unsigned(state, now_secs());
    (!installs_itself && on()).then_some(latest)
}

pub fn upgrade_hint() -> String {
    hint_for(&own_path(), cfg!(feature = "engine"), cfg!(windows))
}

fn hint_for(path: &str, full_edition: bool, windows: bool) -> String {
    match upgrade_command(path, full_edition, windows) {
        Some(command) => format!("Upgrade: {command}"),
        None => format!("See {RELEASES_PAGE}"),
    }
}

fn upgrade_command(path: &str, full_edition: bool, windows: bool) -> Option<String> {
    if let Some((_, rest)) = path.split_once("/Cellar/") {
        let formula = rest.split('/').next().filter(|name| !name.is_empty())?;
        return Some(format!("brew upgrade {formula}"));
    }
    if path.contains("/WinGet/") {
        return Some("winget upgrade rtk-ai.rtk".to_string());
    }
    if path.contains("/.cargo/bin/") {
        let edition = if full_edition {
            ""
        } else {
            " --no-default-features"
        };
        return Some(format!(
            "cargo install --git https://github.com/rtk-ai/rtk --branch master rtk{edition}"
        ));
    }
    let script_folder = Path::new(path)
        .parent()
        .is_some_and(|folder| folder.ends_with(".local/bin"));
    if windows || !script_folder {
        return None;
    }
    let edition = if full_edition { "" } else { "RTK_EDITION=oss " };
    Some(format!("curl -fsSL {INSTALL_SCRIPT} | {edition}sh"))
}

fn text(state: &State, latest: Version) -> String {
    text_for(state, latest, availability().is_ok())
}

fn text_for(state: &State, latest: Version, replaceable: bool) -> String {
    let current = env!("CARGO_PKG_VERSION");
    let can_be_offered =
        state.enabled != Some(true) && super::turned_off_by_setting().is_none() && replaceable;
    let hint = if can_be_offered {
        format!("Let rtk do it: rtk auto-update on · {}", upgrade_hint())
    } else {
        upgrade_hint()
    };
    let unsigned = replaceable
        && same_major(latest)
        && super::installs(state)
        && left_unsigned(state, now_secs());
    let why = if unsigned {
        "rtk did not install it: the release is not signed for automatic updates. "
    } else {
        ""
    };
    format!("[rtk] v{latest} is out (you have {current}). {why}{hint}")
}

fn tagged(notice: &str) -> String {
    format!("[rtk] {}", notice.strip_prefix("rtk ").unwrap_or(notice))
}

fn take_note() -> Option<String> {
    try_update_state(|state| state.notice.take()).map(|notice| tagged(&notice))
}

fn has_note_to_show(state: &State) -> bool {
    state.notice.is_some() && checks_turned_off().is_none()
}

pub fn terminal_notice() -> Option<String> {
    let state = load_state();
    if has_note_to_show(&state) {
        return take_note();
    }
    to_tell(&state).map(|latest| text(&state, latest))
}

pub fn agent_notice_pending() -> bool {
    let state = load_state();
    has_note_to_show(&state) || not_announced(&state).is_some_and(|_| to_tell(&state).is_some())
}

fn not_announced(state: &State) -> Option<Version> {
    newer(state).filter(|latest| state.announced.as_deref() != Some(&latest.to_string()))
}

pub fn take_agent_notice() -> Option<String> {
    let state = load_state();
    if has_note_to_show(&state) {
        return take_note();
    }
    not_announced(&state)?;
    let latest = to_tell(&state)?;
    try_update_state(|state| {
        not_announced(state)?;
        state.announced = Some(latest.to_string());
        Some(text(state, latest))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::auto_update::update_state;

    fn version(text: &str) -> Version {
        Version::parse(text).expect("version")
    }

    fn told(latest: &str) -> State {
        State {
            latest: Some(latest.to_string()),
            ..State::default()
        }
    }

    fn eventually<T>(mut attempt: impl FnMut() -> Option<T>) -> Option<T> {
        (0..100).find_map(|_| {
            attempt().or_else(|| {
                std::thread::sleep(std::time::Duration::from_millis(20));
                None
            })
        })
    }

    #[test]
    fn the_release_is_read_from_the_redirect() {
        let tag = |location: &str| version_in(location).map(|v| v.to_string());
        assert_eq!(
            tag("https://github.com/rtk-ai/rtk/releases/tag/v1.4.0").as_deref(),
            Some("1.4.0")
        );
        for other in [
            "https://github.com/rtk-ai/rtk/releases",
            "https://github.com/rtk-ai/rtk/releases/tag/v1.4.0-rc.1",
            "https://github.com/rtk-ai/rtk/releases/tag/v1.4.0;rm",
            "https://github.com/login",
        ] {
            assert_eq!(tag(other), None, "{other}");
        }
    }

    #[test]
    fn only_a_later_release_not_rolled_back_is_told() {
        let current = version("1.3.0");
        assert_eq!(newer_than(&State::default(), current), None);
        assert_eq!(newer_than(&told("1.3.0"), current), None);
        assert_eq!(newer_than(&told("1.2.9"), current), None);
        assert_eq!(newer_than(&told("garbled"), current), None);
        assert_eq!(
            newer_than(&told("1.10.0"), current),
            Some(version("1.10.0"))
        );
        let rolled_back = State {
            skipped: vec!["1.4.0".to_string()],
            ..told("1.4.0")
        };
        assert_eq!(newer_than(&rolled_back, current), None);
    }

    #[test]
    fn every_install_gets_the_command_that_upgrades_it() {
        let curl = format!("Upgrade: curl -fsSL {INSTALL_SCRIPT} | sh");
        let curl_oss = format!("Upgrade: curl -fsSL {INSTALL_SCRIPT} | RTK_EDITION=oss sh");
        let releases = format!("See {RELEASES_PAGE}");
        for (path, full, windows, expected) in [
            (
                "/opt/homebrew/Cellar/rtk/1.3.0/bin/rtk",
                true,
                false,
                "Upgrade: brew upgrade rtk",
            ),
            (
                "/home/linuxbrew/.linuxbrew/Cellar/rtk-oss/1.3.0/bin/rtk",
                false,
                false,
                "Upgrade: brew upgrade rtk-oss",
            ),
            (
                "C:/Users/a/AppData/Local/Microsoft/WinGet/Packages/rtk-ai.rtk/rtk.exe",
                true,
                true,
                "Upgrade: winget upgrade rtk-ai.rtk",
            ),
            (
                "/Users/a/.cargo/bin/rtk",
                true,
                false,
                "Upgrade: cargo install --git https://github.com/rtk-ai/rtk --branch master rtk",
            ),
            (
                "/Users/a/.cargo/bin/rtk",
                false,
                false,
                "Upgrade: cargo install --git https://github.com/rtk-ai/rtk --branch master rtk --no-default-features",
            ),
            ("/Users/a/.local/bin/rtk", true, false, curl.as_str()),
            ("/Users/a/.local/bin/rtk", false, false, curl_oss.as_str()),
            ("C:/Users/a/.local/bin/rtk.exe", true, true, &releases),
            ("/usr/bin/rtk", true, false, &releases),
            ("/Users/a/tools/rtk", true, false, &releases),
            ("", true, false, &releases),
        ] {
            assert_eq!(hint_for(path, full, windows), expected, "{path}");
        }
    }

    #[test]
    fn a_build_tree_is_not_an_install() {
        assert!(is_build_tree("/Users/a/rtk/target/debug/rtk"));
        assert!(is_build_tree("C:/rtk/target/release/rtk.exe"));
        assert!(!is_build_tree("/Users/a/.local/bin/rtk"));
    }

    #[test]
    fn both_settings_turn_the_check_off() {
        user_env::with_vars(&[(DISABLE_CHECK_ENV, Some("1"))], || {
            assert_eq!(checks_turned_off().as_deref(), Some(DISABLE_CHECK_ENV));
            assert!(!on());
        });
        let config: crate::core::config::Config =
            toml::from_str("[update]\ncheck = false").expect("config");
        assert_eq!(config.update.check, Some(false));
        assert_eq!(config.update.auto, None);
    }

    #[test]
    fn an_opt_out_counts_whatever_else_the_config_holds() {
        let root = crate::core::test_isolation::tempdir();
        let settings = [(DISABLE_CHECK_ENV, None), (super::super::DISABLE_ENV, None)];
        crate::core::test_isolation::with_root(root.path(), || {
            user_env::with_vars(&settings, || {
                let folder = crate::core::user_dirs::config().expect("config folder");
                std::fs::create_dir_all(&folder).expect("folder");
                let file = folder.join("config.toml");
                let yes = State {
                    enabled: Some(true),
                    ..State::default()
                };
                let state = || (checks_turned_off().is_none(), super::super::installs(&yes));
                assert_eq!(state(), (true, true));
                for (text, expected) in [
                    ("[update]\n", (true, true)),
                    ("[tracking]\ndatabase_path = \"/a/b.db\"", (true, true)),
                    (
                        "[update]\nauto = false\n[tracking]\nenabled = \"yes\"",
                        (true, false),
                    ),
                    (
                        "[update]\ncheck = false\n[tracking]\nenabled = \"yes\"",
                        (false, false),
                    ),
                    ("[update]\nauto = \"no\"", (false, false)),
                    ("[update", (false, false)),
                ] {
                    std::fs::write(&file, text).expect("config");
                    assert_eq!(state(), expected, "{text}");
                }
                #[cfg(unix)]
                {
                    std::fs::remove_file(&file).expect("removed");
                    std::os::unix::fs::symlink(root.path().join("unmounted"), &file).expect("link");
                    assert_eq!(state(), (false, false));
                }
            });
        });
    }

    #[test]
    fn a_note_of_what_rtk_did_is_taken_once_and_comes_first() {
        let root = crate::core::test_isolation::tempdir();
        crate::core::test_isolation::with_root(root.path(), || {
            assert!(!agent_notice_pending());
            update_state(|state| {
                state.latest = Some("999.0.0".to_string());
                state.notice = Some("rtk updated itself from 1.3.0 to 1.4.0".to_string());
            })
            .expect("saved");
            user_env::with_vars(&[(DISABLE_CHECK_ENV, None)], || {
                assert!(agent_notice_pending());
                assert_eq!(
                    eventually(take_agent_notice).as_deref(),
                    Some("[rtk] updated itself from 1.3.0 to 1.4.0")
                );
            });
            assert_eq!(load_state().notice, None);
        });
    }

    #[test]
    fn a_note_waits_while_the_check_is_turned_off() {
        let root = crate::core::test_isolation::tempdir();
        crate::core::test_isolation::with_root(root.path(), || {
            update_state(|state| {
                state.notice = Some("rtk updated itself from 1.3.0 to 1.4.0".to_string());
            })
            .expect("saved");
            user_env::with_vars(&[(DISABLE_CHECK_ENV, Some("1"))], || {
                assert!(!agent_notice_pending());
                assert_eq!(take_agent_notice(), None);
                assert_eq!(terminal_notice(), None);
            });
            assert!(load_state().notice.is_some());
            user_env::with_vars(&[(DISABLE_CHECK_ENV, None)], || {
                assert!(agent_notice_pending());
                assert_eq!(
                    eventually(terminal_notice).as_deref(),
                    Some("[rtk] updated itself from 1.3.0 to 1.4.0")
                );
            });
        });
    }

    #[test]
    fn a_release_left_unsigned_says_why_it_was_not_installed() {
        let unsigned = |enabled, since| State {
            enabled: Some(enabled),
            unsigned_since: Some(since),
            ..told("999.0.0")
        };
        user_env::with_vars(
            &[(DISABLE_CHECK_ENV, None), (super::super::DISABLE_ENV, None)],
            || {
                let same_major = Version::parse(&format!(
                    "{}.999.0",
                    current_version().expect("a release version").major()
                ))
                .expect("version");
                let why = "not signed for automatic updates";
                let says_why = |state: &State| text_for(state, same_major, true).contains(why);
                assert!(!text_for(&unsigned(true, 1), same_major, false).contains(why));
                assert!(!text_for(&unsigned(true, 1), version("999.0.0"), true).contains(why));
                assert!(says_why(&unsigned(true, 1)));
                assert!(!says_why(&unsigned(true, now_secs())));
                assert!(!says_why(&unsigned(false, 1)));
            },
        );
    }

    #[test]
    fn a_release_is_announced_once() {
        let mut state = told("999.0.0");
        assert_eq!(not_announced(&state), Some(version("999.0.0")));
        state.announced = Some("999.0.0".to_string());
        assert_eq!(not_announced(&state), None);
        state.latest = Some("999.0.1".to_string());
        assert_eq!(not_announced(&state), Some(version("999.0.1")));
    }

    #[test]
    fn the_latest_release_is_asked_without_following_the_redirect() {
        let (port, server) = http::test_server::serve_once_with(
            "302 Found",
            "Location: https://github.com/rtk-ai/rtk/releases/tag/v1.4.0\r\n",
            "",
        );
        let latest = latest_release(&format!("http://127.0.0.1:{port}/latest"));
        assert_eq!(latest.expect("a release"), version("1.4.0"));
        let request = server.join().expect("request").to_lowercase();
        assert!(!request.contains(env!("CARGO_PKG_VERSION")), "{request}");
    }
}
