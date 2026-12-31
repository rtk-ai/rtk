//! The projects whose `.claude/settings.local.json` a project `rtk init` left
//! an rtk hook or a dependency key in, so `rtk init -g --uninstall` can take
//! them out again after the project itself is out of sight.

use crate::core::user_dirs;
use std::path::{Path, PathBuf};

const FILE: &str = "init-projects.json";

fn list_path() -> Option<PathBuf> {
    user_dirs::env_path("RTK_INIT_PROJECTS")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| user_dirs::data().map(|dir| dir.join(FILE)))
}

enum Record {
    Missing,
    Listed(Vec<PathBuf>),
    Unreadable(String),
}

fn read_list(path: &Path) -> Record {
    match std::fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str::<Vec<PathBuf>>(&text) {
            Ok(list) => Record::Listed(list),
            Err(e) => Record::Unreadable(e.to_string()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Record::Missing,
        Err(e) => Record::Unreadable(e.to_string()),
    }
}

fn locked(path: &Path) -> anyhow::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))?;
    lock.lock()?;
    Ok(lock)
}

fn write_list(path: &Path, list: &[PathBuf]) -> anyhow::Result<()> {
    let text = serde_json::to_string_pretty(list)?;
    let _scope = super::ProjectScope::suspend();
    super::atomic_write(path, &text)
}

pub(super) fn holds_rtk(settings: &Path) -> bool {
    let Ok(Some(mut root)) = super::read_json_file(settings) else {
        return false;
    };
    if super::claude::remove_proxy_env_from_json(&mut root.clone()) {
        return true;
    }
    #[cfg(feature = "engine")]
    {
        let keys = crate::core::deps::recorded_key_envs();
        let has_key = root
            .get("env")
            .and_then(|env| env.as_object())
            .is_some_and(|env| {
                keys.iter().any(|key| {
                    env.get(key).and_then(|v| v.as_str()) == Some(super::dependency::KEY_VALUE)
                })
            });
        if has_key {
            return true;
        }
    }
    super::claude::remove_hook_from_json(&mut root)
}

pub(super) fn record_if_set_up(settings: &Path) {
    if !holds_rtk(settings) {
        return;
    }
    let Ok(settings) = std::path::absolute(settings) else {
        return;
    };
    let Some(project) = settings.parent().and_then(Path::parent) else {
        return;
    };
    let project = project.to_path_buf();
    if project.as_os_str().is_empty() {
        return;
    }
    let Some(path) = list_path() else {
        return;
    };
    let added = locked(&path).and_then(|_lock| match read_list(&path) {
        Record::Unreadable(e) => Err(anyhow::anyhow!(
            "it could not be read ({e}), so rtk left it as it is"
        )),
        Record::Listed(list) if list.contains(&project) => Ok(()),
        Record::Listed(mut list) => {
            list.push(project);
            write_list(&path, &list)
        }
        Record::Missing => write_list(&path, &[project]),
    });
    if let Err(e) = added {
        eprintln!(
            "  [warn] {} was not updated: {e:#}; `rtk init --uninstall` in this project removes its hook.",
            path.display()
        );
    }
}

pub(super) struct ToClean {
    pub settings: Vec<PathBuf>,
    pub unreadable: bool,
}

pub(super) fn settings_to_clean() -> ToClean {
    let mut unreadable = false;
    let listed = match list_path().map(|path| (read_list(&path), path)) {
        Some((Record::Listed(list), _)) => list,
        Some((Record::Unreadable(e), path)) => {
            unreadable = true;
            eprintln!(
                "  [warn] {} could not be read ({e}); rtk keeps it, so check the projects it lists by hand.",
                path.display()
            );
            Vec::new()
        }
        _ => Vec::new(),
    };
    let mut settings: Vec<PathBuf> = listed
        .into_iter()
        .map(|project| {
            project
                .join(".claude")
                .join(crate::hooks::constants::SETTINGS_LOCAL_JSON)
        })
        .filter(|settings| settings.is_file())
        .collect();
    let here = std::path::absolute(super::claude::project_local_settings())
        .unwrap_or_else(|_| super::claude::project_local_settings());
    if !settings.contains(&here) && holds_rtk(&here) {
        settings.push(here);
    }
    ToClean {
        settings,
        unreadable,
    }
}

pub(super) fn forget(cleaned: &[PathBuf]) {
    let Some(path) = list_path() else {
        return;
    };
    if !path.exists() {
        return;
    }
    let cleaned: Vec<&Path> = cleaned
        .iter()
        .filter_map(|settings| settings.parent().and_then(Path::parent))
        .collect();
    let forgotten = locked(&path).and_then(|_lock| match read_list(&path) {
        Record::Listed(list) => {
            let left: Vec<PathBuf> = list
                .into_iter()
                .filter(|project| {
                    !cleaned.contains(&project.as_path())
                        && project
                            .join(".claude")
                            .join(crate::hooks::constants::SETTINGS_LOCAL_JSON)
                            .is_file()
                })
                .collect();
            if left.is_empty() {
                // nosemgrep: filesystem-deletion -- rtk's own list of the projects it set up, empty once each is cleaned
                std::fs::remove_file(&path)?;
                Ok(())
            } else {
                write_list(&path, &left)
            }
        }
        Record::Missing | Record::Unreadable(_) => Ok(()),
    });
    if let Err(e) = forgotten {
        eprintln!("  [warn] {} was not updated: {e:#}", path.display());
    }
}
