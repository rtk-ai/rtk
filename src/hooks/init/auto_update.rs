//! The automatic-update question of `rtk init`. It is asked once per
//! computer, before the telemetry question, only in a terminal and only for an
//! rtk that can replace itself. Yes is the preselected answer. A yes or a no is
//! kept in rtk's data folder and the question does not come back; a question
//! left unanswered (Esc) is asked again by the next `rtk init`.
//! `rtk auto-update on|off` changes the answer later.

use crate::core::{ask, auto_update};
use anyhow::{Context, Result};
use std::io::{BufRead, IsTerminal};

const QUESTION: &str = "Keep RTK up to date automatically? (highly recommended)";

pub fn ask_once(dry_run: bool) -> Result<()> {
    if dry_run
        || auto_update::load_state().enabled.is_some()
        || auto_update::turned_off_by_setting().is_some()
        || !std::io::stdin().is_terminal()
        || ask::in_ci()
    {
        return Ok(());
    }
    if auto_update::availability().is_err() {
        return Ok(());
    }
    let menu = ask::interactive();
    let explain = |line: &str| {
        if menu {
            println!("{line}");
        } else {
            eprintln!("{line}");
        }
    };
    for line in explanation() {
        explain(&line);
    }
    let answer = if menu {
        ask::confirm_yes_unless_dismissed(
            QUESTION,
            "install signed updates once a day",
            "update rtk yourself",
        )?
    } else {
        eprint!("{QUESTION} [Y/n] ");
        read_answer(&mut std::io::stdin().lock())?
    };
    let Some(accepted) = answer else {
        return Ok(());
    };
    for line in apply(accepted) {
        explain(&line);
    }
    Ok(())
}

fn explanation() -> Vec<String> {
    vec![
        String::new(),
        "--- Automatic updates ---".to_string(),
        "Highly recommended: you get fixes and new filters without thinking about it.".to_string(),
        "RTK can keep itself up to date. Once a day it checks for a new release and".to_string(),
        "installs it only if it is signed by the RTK maintainers and at least 7 days old."
            .to_string(),
        "The previous version is kept so you can go back.".to_string(),
        String::new(),
        format!(
            "  Turn off:  rtk auto-update off  (or set {}=1)",
            auto_update::DISABLE_ENV
        ),
        "  Undo:      rtk auto-update rollback".to_string(),
        format!("  Details:   {}", auto_update::DOCS),
        String::new(),
    ]
}

fn read_answer(input: &mut impl BufRead) -> Result<Option<bool>> {
    let mut line = String::new();
    let read = input
        .read_line(&mut line)
        .context("Failed to read user input")?;
    if read == 0 {
        return Ok(None);
    }
    Ok(match line.trim().to_lowercase().as_str() {
        "" | "y" | "yes" => Some(true),
        "n" | "no" => Some(false),
        _ => None,
    })
}

fn apply(accepted: bool) -> Vec<String> {
    match (auto_update::record_choice(accepted), accepted) {
        (Ok(()), true) => {
            vec!["  Automatic updates on. Turn off anytime: rtk auto-update off".to_string()]
        }
        (Ok(()), false) => {
            let mut lines =
                vec!["  Automatic updates off. Turn on later: rtk auto-update on".to_string()];
            if auto_update::available::on() {
                lines.push(format!(
                    "  You are still told when a new version is out ({}=1 stops that)",
                    auto_update::available::DISABLE_CHECK_ENV
                ));
            }
            lines
        }
        (Err(e), _) => vec![format!("  [warn] your answer was not saved: {e:#}")],
    }
}

pub fn uninstall_lines(dry_run: bool) -> Vec<String> {
    if auto_update::load_state().enabled != Some(true) {
        return Vec::new();
    }
    if !dry_run && let Err(e) = auto_update::record_choice(false) {
        eprintln!("  [warn] automatic updates were not turned off: {e:#}");
        return Vec::new();
    }
    vec!["Automatic updates: turned off".to_string()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enter_takes_the_preselected_yes_and_only_a_clear_answer_is_kept() {
        for (typed, expected) in [
            ("\n", Some(true)),
            ("y\n", Some(true)),
            ("YES\n", Some(true)),
            ("n\n", Some(false)),
            ("No\n", Some(false)),
            ("maybe\n", None),
            ("", None),
        ] {
            let answer = read_answer(&mut typed.as_bytes()).expect("read");
            assert_eq!(answer, expected, "{typed:?}");
        }
    }

    #[test]
    fn the_explanation_says_how_to_turn_it_off_and_undo() {
        let text = explanation().join("\n");
        assert!(text.contains("rtk auto-update off"));
        assert!(text.contains(auto_update::DISABLE_ENV));
        assert!(text.contains("rtk auto-update rollback"));
        assert!(text.contains("signed"));
        assert!(text.contains("7 days"));
        assert!(text.contains("Highly recommended"));
        assert!(QUESTION.contains("highly recommended"));
    }

    #[test]
    fn a_dry_run_or_a_test_build_never_asks() {
        crate::core::test_isolation::with_root(
            crate::core::test_isolation::tempdir().path(),
            || {
                ask_once(true).expect("dry run");
                ask_once(false).expect("no key in a test build");
                assert_eq!(auto_update::load_state().enabled, None);
            },
        );
    }

    #[test]
    fn uninstall_turns_updates_off_only_when_they_were_on() {
        crate::core::test_isolation::with_root(
            crate::core::test_isolation::tempdir().path(),
            || {
                assert!(uninstall_lines(false).is_empty());
                assert_eq!(auto_update::load_state().enabled, None);
                auto_update::record_choice(true).expect("saved");
                assert_eq!(uninstall_lines(true).len(), 1);
                assert_eq!(auto_update::load_state().enabled, Some(true));
                assert_eq!(uninstall_lines(false).len(), 1);
                assert_eq!(auto_update::load_state().enabled, Some(false));
            },
        );
    }
}
