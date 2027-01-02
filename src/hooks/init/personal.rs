//! Keeps a file a project `rtk init` writes for one person out of commits, the
//! way Claude Code keeps `.claude/settings.local.json` out: the first time the
//! file is written in a git repository that does not already ignore it, its
//! pattern goes into the global git excludes file.

#[cfg(not(test))]
use crate::core::child_command::ChildCommand;
use anyhow::{Context, Result};
use std::io::Write;
use std::path::{Path, PathBuf};

pub(super) const CLAUDE_LOCAL_SETTINGS: &str = "**/.claude/settings.local.json";
#[cfg(feature = "engine")]
pub(super) const PROJECT_PIPELINES: &str = "**/.rtk/pipelines/";

pub(super) fn keep_out_of_commits(path: &Path, pattern: &str, dry_run: bool) {
    let Some(plan) = plan_for(path) else {
        return;
    };
    let excludes = match plan {
        Plan::Tracked => {
            println!(
                "  {}: git tracks this personal file, so it reaches your commits; `git rm --cached {}` keeps it out",
                path.display(),
                path.display()
            );
            return;
        }
        Plan::ByHand(configured) => {
            print_by_hand(path, pattern, configured.as_deref());
            return;
        }
        Plan::Append(excludes) => excludes,
    };
    if dry_run {
        println!("[dry-run] would add {pattern} to {}", excludes.display());
        return;
    }
    match append_pattern(&excludes, pattern) {
        Ok(_) if ignored_now(path) => println!(
            "  {}: added {pattern}, so git leaves this personal file out of your commits",
            excludes.display()
        ),
        Ok(_) => println!(
            "  {}: personal file, but a rule in this repository's ignore files still lets git see it, so keep it out of your commits",
            path.display()
        ),
        Err(e) => eprintln!(
            "  [warn] {pattern} not added to {}: {e:#}. Keep {} out of your commits.",
            excludes.display(),
            path.display()
        ),
    }
}

#[cfg_attr(test, allow(dead_code))]
enum Plan {
    Tracked,
    ByHand(Option<String>),
    Append(PathBuf),
}

fn print_by_hand(path: &Path, pattern: &str, configured: Option<&str>) {
    let file = match configured {
        Some(value) => format!("the excludes file your git config names ({value})"),
        None => "a file git reads for ignore patterns, such as .git/info/exclude".to_string(),
    };
    println!(
        "  {}: personal file; add {pattern} to {file} to keep it out of your commits",
        path.display()
    );
}

#[cfg(not(test))]
fn plan_for(path: &Path) -> Option<Plan> {
    let path = std::path::absolute(path).ok()?;
    let dir = path.ancestors().skip(1).find(|dir| dir.is_dir())?;
    let inside = git(dir, &["rev-parse", "--is-inside-work-tree"])?;
    if inside.exit_code != 0 || inside.stdout.trim() != "true" {
        return None;
    }
    let target = path.to_string_lossy();
    let tracked = git(dir, &["ls-files", "--error-unmatch", "--", &target])?;
    if tracked.exit_code == 0 {
        return Some(Plan::Tracked);
    }
    let raw = git(dir, &["config", "--global", "--get", "core.excludesFile"])
        .filter(|out| out.exit_code == 0)
        .map(|out| out.stdout.trim().to_string())
        .filter(|value| !value.is_empty());
    let ignored = git(dir, &["check-ignore", "-q", "--no-index", "--", &target])?;
    match ignored.exit_code {
        0 => return None,
        1 => {}
        _ => return Some(Plan::ByHand(raw)),
    }
    let configured = match raw {
        None => None,
        Some(raw) => {
            let expanded = git(
                dir,
                &[
                    "config",
                    "--global",
                    "--type=path",
                    "--get",
                    "core.excludesFile",
                ],
            )
            .filter(|out| out.exit_code == 0)
            .map(|out| out.stdout.trim().to_string())
            .filter(|value| Path::new(value).is_absolute());
            match expanded {
                Some(value) => Some(value),
                None => return Some(Plan::ByHand(Some(raw))),
            }
        }
    };
    global_excludes_file(
        configured.as_deref(),
        crate::core::user_dirs::home().as_deref(),
        crate::core::user_env::var("XDG_CONFIG_HOME").as_deref(),
    )
    .map(Plan::Append)
}

#[cfg(test)]
fn plan_for(_path: &Path) -> Option<Plan> {
    None
}

#[cfg(not(test))]
fn ignored_now(path: &Path) -> bool {
    let Ok(path) = std::path::absolute(path) else {
        return false;
    };
    let Some(dir) = path.ancestors().skip(1).find(|dir| dir.is_dir()) else {
        return false;
    };
    let target = path.to_string_lossy();
    git(dir, &["check-ignore", "-q", "--no-index", "--", &target])
        .is_some_and(|out| out.exit_code == 0)
}

#[cfg(test)]
fn ignored_now(_path: &Path) -> bool {
    false
}

#[cfg(not(test))]
pub(super) fn tracked_by_git(path: &Path) -> bool {
    let Ok(path) = std::path::absolute(path) else {
        return false;
    };
    let Some(dir) = path.ancestors().skip(1).find(|dir| dir.is_dir()) else {
        return false;
    };
    let target = path.to_string_lossy();
    git(dir, &["ls-files", "--error-unmatch", "--", &target]).is_some_and(|out| out.exit_code == 0)
}

#[cfg(test)]
pub(super) fn tracked_by_git(_path: &Path) -> bool {
    false
}

#[cfg(not(test))]
fn git(dir: &Path, args: &[&str]) -> Option<crate::core::stream::CaptureResult> {
    let mut cmd = ChildCommand::new("git");
    cmd.args(["-c", "core.fsmonitor=false"])
        .args(args)
        .current_dir(dir);
    crate::core::stream::exec_capture_unguarded(&mut cmd).ok()
}

fn global_excludes_file(
    configured: Option<&str>,
    home: Option<&Path>,
    xdg_config_home: Option<&str>,
) -> Option<PathBuf> {
    if let Some(value) = configured.map(str::trim).filter(|v| !v.is_empty()) {
        if let Some(rest) = value.strip_prefix("~/") {
            return home.map(|home| home.join(rest));
        }
        if Path::new(value).is_absolute() {
            return Some(PathBuf::from(value));
        }
    }
    match xdg_config_home.filter(|dir| Path::new(dir).is_absolute()) {
        Some(dir) => Some(Path::new(dir).join("git").join("ignore")),
        None => home.map(|home| home.join(".config").join("git").join("ignore")),
    }
}

fn append_pattern(file: &Path, pattern: &str) -> Result<bool> {
    let existing = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("read {}", file.display())),
    };
    if existing.lines().any(|line| line.trim() == pattern) {
        return Ok(false);
    }
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let separator = if existing.is_empty() || existing.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let mut out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)
        .with_context(|| format!("open {}", file.display()))?;
    writeln!(out, "{separator}{pattern}").with_context(|| format!("write {}", file.display()))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_excludes_file_is_found_like_claude_code_finds_it() {
        let root = if cfg!(windows) { "C:\\" } else { "/" };
        let home = Path::new(root).join("home").join("me");
        let etc = Path::new(root).join("etc").join("ignore");
        let xdg = Path::new(root).join("xdg");
        let etc_text = etc.to_string_lossy();
        let xdg_text = xdg.to_string_lossy();
        assert_eq!(
            global_excludes_file(Some("~/.gitignore_global\n"), Some(&home), None),
            Some(home.join(".gitignore_global"))
        );
        assert_eq!(
            global_excludes_file(Some(&etc_text), Some(&home), Some(&xdg_text)),
            Some(etc.clone())
        );
        assert_eq!(
            global_excludes_file(Some("relative"), Some(&home), Some(&xdg_text)),
            Some(xdg.join("git").join("ignore"))
        );
        assert_eq!(
            global_excludes_file(None, Some(&home), Some("not/absolute")),
            Some(home.join(".config").join("git").join("ignore"))
        );
        assert_eq!(global_excludes_file(None, None, None), None);
    }

    #[test]
    fn a_pattern_is_appended_once_on_its_own_line() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("git").join("ignore");
        assert!(append_pattern(&file, CLAUDE_LOCAL_SETTINGS).expect("first"));
        assert!(!append_pattern(&file, CLAUDE_LOCAL_SETTINGS).expect("second"));
        std::fs::write(&file, "*.log").expect("seed");
        assert!(append_pattern(&file, CLAUDE_LOCAL_SETTINGS).expect("after a line"));
        assert_eq!(
            std::fs::read_to_string(&file).expect("read"),
            format!("*.log\n{CLAUDE_LOCAL_SETTINGS}\n")
        );
    }
}
