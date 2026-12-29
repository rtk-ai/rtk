use std::path::PathBuf;
use std::time::Duration;

use colored::Colorize;

const PRO_URL: &str = "https://pro.rtk-ai.app/";
const INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const MARKER: &str = "pro-hint-shown";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    Init,
    Gain,
    #[cfg(feature = "engine")]
    PipelineAdd,
    #[cfg(feature = "engine")]
    PipelineShare,
    ProxySetup,
}

impl Place {
    fn tag(self) -> &'static str {
        match self {
            Self::Init => "init",
            Self::Gain => "gain",
            #[cfg(feature = "engine")]
            Self::PipelineAdd => "pipeline-add",
            #[cfg(feature = "engine")]
            Self::PipelineShare => "pipeline-share",
            Self::ProxySetup => "proxy-setup",
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::Init => {
                "Scale AI agents. Stay in control.\nRTK Pro is the control layer for every AI agent in your team: it stops risky\ncommands, masks secrets and cuts wasted spend. Free up to 20 people."
            }
            Self::Gain => {
                "You optimized your agent. RTK Pro protects and optimizes your whole team's,\nand everyone plays by the same rules. Free up to 20 people."
            }
            #[cfg(feature = "engine")]
            Self::PipelineAdd | Self::PipelineShare => {
                "Give this pipeline to your team: RTK Pro sets it up once for everyone.\nFree up to 20 people."
            }
            Self::ProxySetup => {
                "One proxy for your whole team, with costs per person: RTK Pro.\nFree up to 20 people."
            }
        }
    }
}

pub fn allowed(enabled: bool, env: Option<&str>) -> bool {
    enabled && env != Some("0")
}

pub fn enabled() -> bool {
    allowed(
        crate::core::config::cached_config().display.pro_hint,
        crate::core::user_env::var("RTK_PRO_HINT").as_deref(),
    )
}

fn marker() -> Option<PathBuf> {
    crate::core::tracking::get_db_path()
        .ok()
        .map(|db| db.with_file_name(MARKER))
}

fn due(enabled: bool, since_last_shown: Option<Duration>) -> bool {
    enabled && since_last_shown.is_none_or(|elapsed| elapsed >= INTERVAL)
}

pub fn due_today() -> bool {
    let since_last_shown = marker()
        .and_then(|m| std::fs::metadata(m).ok())
        .and_then(|md| md.modified().ok())
        .and_then(|t| t.elapsed().ok());
    due(enabled(), since_last_shown)
}

pub fn text(place: Place) -> String {
    format!(
        "{}\nLearn more: {PRO_URL}?rtk_from=oss-cli-{}",
        place.message(),
        place.tag()
    )
}

pub fn print(place: Place) {
    for line in text(place).lines() {
        println!("{}", line.cyan());
    }
    if let Some(m) = marker() {
        if let Some(dir) = m.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(m, b"");
    }
}

pub fn print_after_command(place: Place) {
    use std::io::IsTerminal;
    if std::io::stdout().is_terminal() && !crate::core::ask::in_ci() && due_today() {
        println!();
        print(place);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLACES: &[Place] = &[
        Place::Init,
        Place::Gain,
        #[cfg(feature = "engine")]
        Place::PipelineAdd,
        #[cfg(feature = "engine")]
        Place::PipelineShare,
        Place::ProxySetup,
    ];

    #[test]
    fn config_or_env_turns_it_off() {
        assert!(allowed(true, None));
        assert!(allowed(true, Some("1")));
        assert!(!allowed(false, None));
        assert!(!allowed(true, Some("0")));
    }

    #[test]
    fn shown_at_most_once_a_day_across_commands() {
        assert!(due(true, None));
        assert!(!due(true, Some(INTERVAL / 2)));
        assert!(due(true, Some(INTERVAL)));
        assert!(!due(false, None));
    }

    #[test]
    fn every_message_links_to_the_home_page_and_tags_its_place() {
        let mut links = std::collections::BTreeSet::new();
        for place in PLACES {
            let text = text(*place);
            let link = text.lines().last().unwrap_or_default().to_string();
            assert!(
                link.starts_with("Learn more: https://pro.rtk-ai.app/?rtk_from=oss-cli-"),
                "{place:?}: {link}"
            );
            assert!(text.contains("RTK Pro"), "{place:?}");
            assert!(text.contains("Free up to 20 people"), "{place:?}");
            assert!(text.lines().all(|l| l.len() <= 80), "{place:?}: {text}");
            assert!(links.insert(link), "{place:?} reuses a tag");
        }
    }
}
