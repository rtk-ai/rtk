//! `rtk auto-update`: show, turn on or off, undo, and run the automatic
//! update of an rtk installed with the install script.

use crate::core::auto_update::{self, State, available};
use anyhow::Result;
use clap::Subcommand;

#[derive(Debug, Subcommand)]
pub enum AutoUpdateSubcommand {
    #[command(about = "Show whether automatic updates are on and what they last did")]
    Status,
    #[command(about = "Turn automatic updates on for this computer")]
    On,
    #[command(about = "Turn automatic updates off")]
    Off,
    #[command(about = "Put back the rtk the last automatic update replaced")]
    Rollback,
    #[command(
        about = "Check the signed feed now and install a due release (what the daily check runs)"
    )]
    Run,
}

pub fn run(command: Option<&AutoUpdateSubcommand>) -> Result<()> {
    match command.unwrap_or(&AutoUpdateSubcommand::Status) {
        AutoUpdateSubcommand::Status => {
            for line in status_lines(&auto_update::load_state()) {
                println!("{line}");
            }
            Ok(())
        }
        AutoUpdateSubcommand::On => turn_on(),
        AutoUpdateSubcommand::Off => turn_off(),
        AutoUpdateSubcommand::Rollback => {
            println!("{}", auto_update::rollback()?);
            Ok(())
        }
        AutoUpdateSubcommand::Run => {
            let stamp = auto_update::now_text();
            match auto_update::run() {
                Ok(line) => {
                    println!("{stamp} {line}");
                    Ok(())
                }
                Err(e) => {
                    eprintln!("{stamp} rtk auto-update: {e:#}");
                    Err(e)
                }
            }
        }
    }
}

fn turn_on() -> Result<()> {
    if let Some(why) = auto_update::turned_off_by_setting() {
        anyhow::bail!("automatic updates are turned off by {why}; change that first")
    }
    let binary = auto_update::availability()
        .map_err(|why| anyhow::anyhow!("automatic updates are not available here: {why}"))?;
    auto_update::record_choice(true)?;
    println!("Automatic updates on for {}.", binary.display());
    println!("  Checked about once a day, in the background, when you use rtk.");
    println!("  Turn off:  rtk auto-update off");
    Ok(())
}

fn turn_off() -> Result<()> {
    auto_update::record_choice(false)?;
    println!("Automatic updates off.");
    Ok(())
}

fn status_lines(state: &State) -> Vec<String> {
    let available = auto_update::availability();
    let turned_off = auto_update::turned_off_by_setting();
    let choice = match state.enabled {
        Some(true) => "on",
        Some(false) => "off",
        None if available.is_ok() && turned_off.is_none() => {
            "not chosen yet (`rtk init` asks once)"
        }
        None => "not chosen yet",
    };
    let mut lines = vec![format!("Automatic updates: {choice}")];
    if let Some(why) = turned_off {
        lines.push(format!("  Turned off by: {why}"));
    }
    lines.push(match available {
        Ok(binary) => format!("  This rtk:   {} (rtk can replace it)", binary.display()),
        Err(why) => format!("  Not available here: {why}"),
    });
    if let (Some(at), Some(result)) = (&state.last_check, &state.last_result) {
        lines.push(format!("  Last check: {at}, {result}"));
    }
    if let Some(latest) = available::newer(state) {
        lines.push(format!(
            "  Newer release: {latest}. {}",
            available::upgrade_hint()
        ));
    }
    if !state.skipped.is_empty() {
        lines.push(format!(
            "  Not installed again: {}",
            state.skipped.join(", ")
        ));
    }
    if let Some(kept) = auto_update::kept_binary().filter(|p| p.is_file()) {
        lines.push(format!("  Previous rtk kept: {}", kept.display()));
    }
    lines.push(format!(
        "  Turn off: rtk auto-update off · details: {}",
        auto_update::DOCS
    ));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_says_the_choice_the_last_check_and_how_to_turn_it_off() {
        let state = State {
            enabled: Some(true),
            last_check: Some("2026-12-18T10:00:00Z".to_string()),
            last_result: Some("rtk 1.3.0 is up to date".to_string()),
            skipped: vec!["1.4.0".to_string()],
            latest: Some("999.0.0".to_string()),
            ..State::default()
        };
        let lines = status_lines(&state).join("\n");
        assert!(lines.starts_with("Automatic updates: on"));
        assert!(lines.contains("Last check: 2026-12-18T10:00:00Z, rtk 1.3.0 is up to date"));
        assert!(lines.contains("Newer release: 999.0.0. "));
        assert!(lines.contains("Not installed again: 1.4.0"));
        assert!(lines.contains("rtk auto-update off"));
    }

    #[test]
    fn a_test_build_explains_why_it_cannot_update_itself() {
        let lines = status_lines(&State::default()).join("\n");
        assert!(lines.contains("not chosen yet"));
        let why = if cfg!(windows) {
            "automatic updates are not supported on Windows yet"
        } else {
            "this build of rtk carries no update key"
        };
        assert!(
            lines.contains(&format!("Not available here: {why}")),
            "{lines}"
        );
    }
}
