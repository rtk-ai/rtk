use super::{InitContext, Written, read_json_file, update_json_file};
use crate::core::deps;
use anyhow::Result;
use colored::Colorize;
use std::path::{Path, PathBuf};

pub(super) const KEY_VALUE: &str = "local";

#[derive(Clone, Copy)]
pub(super) struct Offer<'a> {
    pub changed: bool,
    pub ask: bool,
    pub claude_settings: Option<&'a Path>,
    pub init: &'a str,
    pub reviewed_sha: Option<&'a str>,
    pub ctx: InitContext,
}

pub(super) fn offer(pipeline: &str, file: &Path, offer: Offer) -> Result<()> {
    let Ok(text) = std::fs::read_to_string(file) else {
        return Ok(());
    };
    let Some(parsed) = rtk_engine::pipeline::parse(&text, &file.to_string_lossy()).file else {
        return Ok(());
    };
    if offer.changed && !parsed.dependencies.is_empty() {
        println!(
            "  {}",
            format!(
                "{pipeline}: {} differs from the copy rtk-ai reviewed. rtk keeps your file and installs none of its local services; to use the reviewed copy, move the file aside and run `{}` again.",
                file.display(),
                offer.init
            )
            .yellow()
        );
        return Ok(());
    }
    for (name, def) in &parsed.dependencies {
        let keys = deps::key_envs(def, &parsed.upstreams);
        if let Some(reason) = deps::unusable(def) {
            println!(
                "  {}",
                format!("! {pipeline} uses {name}, which rtk cannot install: {reason}").yellow()
            );
            continue;
        }
        let current = deps::installed_fingerprint(name) == Some(deps::fingerprint(def));
        if current && deps::registered(name) {
            println!("  {name}: already installed");
            hand_over_keys(&offer, &keys)?;
            continue;
        }
        if offer.ctx.dry_run {
            println!("[dry-run] would offer to install {name}, a local service {pipeline} uses");
            continue;
        }
        if deps::answers(def) && !deps::registered(name) {
            println!(
                "  {name}: something already answers on {}; rtk did not install it.",
                def.listen.as_deref().unwrap_or_default()
            );
            print_foreign_hint(name, &keys);
            continue;
        }
        if !offer.ask {
            println!(
                "  {}",
                format!(
                    "{pipeline} uses {name}, a local service rtk installs only after a yes: run `{}` in a terminal.",
                    offer.init
                )
                .yellow()
            );
            continue;
        }
        let mut lines = deps::recipe_lines(name, def);
        lines.push(deps::service_line(name));
        if !keys.is_empty() {
            let pairs: Vec<String> = keys.iter().map(|k| format!("{k}={KEY_VALUE}")).collect();
            match offer.claude_settings {
                Some(settings) => lines.push(format!(
                    "  sets: {} in {}, so the pipeline asks {name}",
                    pairs.join(", "),
                    settings.display()
                )),
                None => lines.push(format!(
                    "  you set: {} in your agent's environment, so the pipeline asks {name}",
                    pairs.join(", ")
                )),
            }
        }
        let held_back = deps::agent_key_envs(def, &parsed.upstreams);
        if !held_back.is_empty() {
            lines.push(format!(
                "  does not set: {}, your agent's credentials; rtk never replaces them",
                crate::core::utils::sanitize_for_terminal(&held_back.join(", "))
            ));
        }
        lines.push(String::new());
        lines.push(match offer.reviewed_sha {
            Some(sha) => format!(
                "Reviewed by rtk-ai at commit {}. The software comes from its authors; rtk-ai takes no responsibility for what it does.",
                crate::core::pipeline_remote::short_sha(sha)
            ),
            None => "This pipeline is not reviewed by rtk-ai. You install this dependency at your own risk.".to_string(),
        });
        lines
            .push("`rtk init -g --uninstall` removes the service and keeps the files.".to_string());
        println!();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        crate::core::pipeline_cmd::warning_panel(
            &format!("{pipeline} uses a local service"),
            &refs,
        );
        let accepted = crate::core::ask::confirm(
            &format!("  Install {name}?"),
            "install it and run it as a user service",
            "the pipeline runs without it",
        )?;
        if !accepted {
            println!("  {name}: not installed; the rules that ask it stay off.");
            continue;
        }
        println!("  Installing {name}…");
        let installed = match deps::install(name, def, &keys) {
            Ok(installed) => installed,
            Err(e) => {
                eprintln!(
                    "{}",
                    format!("rtk: {name} was not installed: {e:#}").yellow()
                );
                if e.downcast_ref::<deps::Busy>().is_some() {
                    continue;
                }
                if deps::registered(name) {
                    println!("  {name}: the version installed before stays in place.");
                } else if let Some(settings) = offer.claude_settings {
                    match remove_key_envs(settings, &keys, offer.ctx) {
                        Ok(removed) if !removed.is_empty() => println!(
                            "  Removed {} from {}: nothing answers for it.",
                            removed.join(", "),
                            settings.display()
                        ),
                        Ok(_) => {}
                        Err(e) => {
                            eprintln!("  [warn] {} was not cleaned: {e:#}", settings.display())
                        }
                    }
                }
                continue;
            }
        };
        match &installed.service {
            deps::Service::Manual(why) => {
                println!("  {name} installed in {}.", installed.dir.display());
                println!("  rtk did not register a service ({why}). Start it with:");
                println!("    {}", deps::manual_command(&installed.dir, def));
            }
            _ => println!(
                "  {name} is starting in the background; its first start can take a few minutes. Log: {}",
                installed.dir.join("service.log").display()
            ),
        }
        hand_over_keys(&offer, &keys)?;
    }
    Ok(())
}

fn hand_over_keys(offer: &Offer, keys: &[String]) -> Result<()> {
    match offer.claude_settings {
        Some(settings) if !keys.is_empty() => set_key_envs(settings, keys, offer.ctx),
        _ => {
            print_key_hint(keys);
            Ok(())
        }
    }
}

fn print_foreign_hint(name: &str, keys: &[String]) {
    if keys.is_empty() {
        return;
    }
    let pairs: Vec<String> = keys.iter().map(|k| format!("{k}={KEY_VALUE}")).collect();
    println!(
        "  If that is your own copy of {name}, set {} yourself; otherwise leave it unset: the pipeline sends content to whatever answers there.",
        pairs.join(", ")
    );
}

fn print_key_hint(keys: &[String]) {
    if keys.is_empty() {
        return;
    }
    let pairs: Vec<String> = keys.iter().map(|k| format!("{k}={KEY_VALUE}")).collect();
    println!(
        "  Set {} in your agent's environment so the pipeline asks it.",
        pairs.join(", ")
    );
}

pub(super) fn set_key_envs(settings: &Path, keys: &[String], ctx: InitContext) -> Result<()> {
    let mut root = read_json_file(settings)?.unwrap_or_else(|| serde_json::json!({}));
    let Some(obj) = root.as_object_mut() else {
        anyhow::bail!("{} is not a JSON object", settings.display());
    };
    let env = obj.entry("env").or_insert_with(|| serde_json::json!({}));
    let Some(env) = env.as_object_mut() else {
        anyhow::bail!("`env` in {} is not an object", settings.display());
    };
    let mut added = Vec::new();
    for key in keys {
        if !env.contains_key(key) {
            env.insert(key.clone(), KEY_VALUE.into());
            added.push(key.as_str());
        }
    }
    if added.is_empty() {
        return Ok(());
    }
    if !ctx.dry_run
        && let Some(parent) = settings.parent()
    {
        std::fs::create_dir_all(parent)?;
    }
    let file = settings
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    update_json_file(
        settings,
        &root,
        ctx,
        &file,
        &format!(
            "[dry-run] would set {} in {}",
            added.join(", "),
            settings.display()
        ),
        false,
        Written::Line(format!("Set {} in {file}", added.join(", "))),
    )?;
    if !ctx.dry_run {
        println!("  Set {} in {}", added.join(", "), settings.display());
    }
    Ok(())
}

pub(super) fn remove_key_envs_from_json(
    root: &mut serde_json::Value,
    keys: &[String],
) -> Vec<String> {
    let Some(env) = root.get_mut("env").and_then(|e| e.as_object_mut()) else {
        return Vec::new();
    };
    let ours: Vec<String> = keys
        .iter()
        .filter(|k| env.get(k.as_str()).and_then(|v| v.as_str()) == Some(KEY_VALUE))
        .cloned()
        .collect();
    for key in &ours {
        env.remove(key);
    }
    if env.is_empty()
        && let Some(obj) = root.as_object_mut()
    {
        obj.remove("env");
    }
    ours
}

pub(super) fn remove_key_envs(
    settings: &Path,
    keys: &[String],
    ctx: InitContext,
) -> Result<Vec<String>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let Some(mut root) = read_json_file(settings)? else {
        return Ok(Vec::new());
    };
    let removed = remove_key_envs_from_json(&mut root, keys);
    if removed.is_empty() {
        return Ok(removed);
    }
    let file = settings
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    update_json_file(
        settings,
        &root,
        ctx,
        &file,
        &format!(
            "[dry-run] would remove {} from {}",
            removed.join(", "),
            settings.display()
        ),
        false,
        Written::Backup,
    )?;
    Ok(removed)
}

pub(super) fn uninstall_lines(settings: &[PathBuf], ctx: InitContext) -> Vec<String> {
    let removed = deps::remove_services(ctx.dry_run);
    let mut lines = removed.lines;
    for path in settings {
        match remove_key_envs(path, &removed.key_envs, ctx) {
            Ok(keys) if !keys.is_empty() => lines.push(format!(
                "{}: removed env {}",
                path.display(),
                keys.join(", ")
            )),
            Ok(_) => {}
            Err(e) => eprintln!("  [warn] {} was not cleaned: {e:#}", path.display()),
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uninstall_takes_back_only_the_value_rtk_wrote() {
        let mut root = serde_json::json!({
            "env": { "RTK_LAYA_TOKEN": "local", "OTHER_TOKEN": "theirs" }
        });
        let keys = vec!["RTK_LAYA_TOKEN".to_string(), "OTHER_TOKEN".to_string()];
        assert_eq!(
            remove_key_envs_from_json(&mut root, &keys),
            ["RTK_LAYA_TOKEN"]
        );
        assert_eq!(
            root,
            serde_json::json!({ "env": { "OTHER_TOKEN": "theirs" } })
        );
        let mut only = serde_json::json!({ "env": { "RTK_LAYA_TOKEN": "local" }, "x": 1 });
        remove_key_envs_from_json(&mut only, &keys);
        assert_eq!(only, serde_json::json!({ "x": 1 }));
    }
}
