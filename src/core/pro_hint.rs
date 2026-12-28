use colored::Colorize;

const PRO_URL: &str = "https://pro.rtk-ai.app/pricing";

pub fn allowed(enabled: bool, env: Option<&str>) -> bool {
    enabled && env != Some("0")
}

pub fn enabled() -> bool {
    allowed(
        crate::core::config::cached_config().display.pro_hint,
        crate::core::user_env::var("RTK_PRO_HINT").as_deref(),
    )
}

pub fn line(from: &str) -> String {
    format!(
        "RTK Pro is free forever as well, try it in your team to get savings per person, the Shield and shared policies: {PRO_URL}?rtk_from=oss-cli-{from}"
    )
}

pub fn print(from: &str) {
    println!("{}", line(from).cyan());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_or_env_turns_it_off() {
        assert!(allowed(true, None));
        assert!(allowed(true, Some("1")));
        assert!(!allowed(false, None));
        assert!(!allowed(true, Some("0")));
    }

    #[test]
    fn line_says_free_and_tags_where_it_was_shown() {
        let init = line("init");
        assert!(init.starts_with("RTK Pro is free forever as well, try it in your team"));
        assert!(init.ends_with(": https://pro.rtk-ai.app/pricing?rtk_from=oss-cli-init"));
        assert!(line("gain").ends_with("?rtk_from=oss-cli-gain"));
        assert!(!init.contains('\n'));
    }
}
