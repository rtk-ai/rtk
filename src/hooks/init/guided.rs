//! `rtk init` without an agent. In a terminal it shows a checkbox menu of the
//! agents the chosen scope supports, then the reviewed-pipeline menu (for the
//! user account with `-g`, for this project without), then runs each picked
//! agent's own setup. Every other run, CI jobs
//! included, sets up Claude Code, as bare `rtk init` always did, and says how
//! to pick another. Runs that name an agent never show the pipeline menu; they
//! change the pipeline only when `--pipeline` asks for it.

use super::{FilterTrust, InitContext, PatchMode};
use crate::core::user_dirs;
use anyhow::Result;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitTarget {
    Claude,
    Codex,
    Cursor,
    Gemini,
    Copilot,
    OpenCode,
    Windsurf,
    Cline,
    Kilocode,
    Kimi,
    Antigravity,
    Trae,
    Wissetty,
    Pi,
    Omp,
    Hermes,
    Droid,
    Vibe,
}

const ALL: [InitTarget; 18] = [
    InitTarget::Claude,
    InitTarget::Codex,
    InitTarget::Cursor,
    InitTarget::Gemini,
    InitTarget::Copilot,
    InitTarget::OpenCode,
    InitTarget::Windsurf,
    InitTarget::Cline,
    InitTarget::Kilocode,
    InitTarget::Kimi,
    InitTarget::Antigravity,
    InitTarget::Trae,
    InitTarget::Wissetty,
    InitTarget::Pi,
    InitTarget::Omp,
    InitTarget::Hermes,
    InitTarget::Droid,
    InitTarget::Vibe,
];

impl InitTarget {
    pub fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
            Self::Cursor => "Cursor",
            Self::Gemini => "Gemini CLI",
            Self::Copilot => "GitHub Copilot",
            Self::OpenCode => "OpenCode",
            Self::Windsurf => "Windsurf",
            Self::Cline => "Cline",
            Self::Kilocode => "Kilo Code",
            Self::Kimi => "Kimi AI",
            Self::Antigravity => "Google Antigravity",
            Self::Trae => "Trae",
            Self::Wissetty => "Wissetty",
            Self::Pi => "Pi",
            Self::Omp => "Oh My Pi",
            Self::Hermes => "Hermes",
            Self::Droid => "Factory Droid",
            Self::Vibe => "Mistral Vibe",
        }
    }

    pub fn supports(self, global: bool) -> bool {
        match self {
            Self::Claude
            | Self::Codex
            | Self::Copilot
            | Self::Antigravity
            | Self::Trae
            | Self::Wissetty
            | Self::Pi
            | Self::Omp
            | Self::Droid => true,
            Self::Cursor
            | Self::Gemini
            | Self::OpenCode
            | Self::Windsurf
            | Self::Vibe
            | Self::Hermes => global,
            Self::Cline | Self::Kilocode | Self::Kimi => !global,
        }
    }

    fn config_dir(self) -> Option<PathBuf> {
        let home = user_dirs::home()?;
        Some(match self {
            Self::Claude => super::resolve_claude_dir().ok()?,
            Self::Codex => user_dirs::env_path("CODEX_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".codex")),
            Self::Copilot => user_dirs::env_path("COPILOT_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".copilot")),
            Self::Hermes => user_dirs::env_path("HERMES_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".hermes")),
            Self::Cursor => home.join(".cursor"),
            Self::Gemini => home.join(".gemini"),
            Self::OpenCode => home.join(".config").join("opencode"),
            Self::Windsurf => home.join(".codeium").join("windsurf"),
            Self::Trae => home.join(".trae"),
            Self::Wissetty => super::wissetty::resolve_wissetty_dir().ok()?,
            Self::Pi => home.join(".pi"),
            Self::Omp => home.join(".omp"),
            Self::Droid => home.join(".factory"),
            Self::Vibe => home.join(".vibe"),
            Self::Cline | Self::Kilocode | Self::Kimi | Self::Antigravity => return None,
        })
    }

    fn detected(self) -> Option<PathBuf> {
        let dir = self.config_dir().filter(|dir| dir.is_dir())?;
        if self == Self::Gemini && !holds_more_than_antigravity(&dir) {
            return None;
        }
        Some(dir)
    }

    fn note(self, global: bool) -> Option<&'static str> {
        (self == Self::Windsurf && global).then_some("writes .windsurfrules in the current folder")
    }
}

fn holds_more_than_antigravity(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            !matches!(
                entry.file_name().to_str(),
                Some("antigravity" | "config" | "GEMINI.md")
            )
        })
    })
}

pub fn guided_allowed(explicit_agent: bool, patch_mode: PatchMode, dry_run: bool) -> bool {
    !explicit_agent
        && matches!(patch_mode, PatchMode::Ask)
        && !dry_run
        && crate::core::ask::interactive()
        && !crate::core::ask::in_ci()
}

pub fn print_default_agent_hint(global: bool, patch_mode: PatchMode, dry_run: bool) {
    let scope = if global { " -g" } else { "" };
    let choose = format!(
        "No agent given: setting up Claude Code. Choose one with `rtk init{scope} --agent <name>` \
         (see `rtk init --help`)"
    );
    if matches!(patch_mode, PatchMode::Ask) && !dry_run {
        eprintln!("{choose}, or run `rtk init{scope}` in a terminal to pick from a menu.");
    } else {
        eprintln!("{choose}.");
    }
}

pub fn run_guided(
    global: bool,
    hook_only: bool,
    patch_mode: PatchMode,
    ctx: InitContext,
    filter_trust: FilterTrust,
    pipeline: Option<&str>,
) -> Result<i32> {
    #[cfg(not(feature = "engine"))]
    if pipeline.is_some() {
        anyhow::bail!("--pipeline needs the full edition of rtk");
    }
    let targets: Vec<InitTarget> = ALL.into_iter().filter(|t| t.supports(global)).collect();
    let found: Vec<Option<PathBuf>> = targets.iter().map(|t| t.detected()).collect();
    let hints: Vec<String> = targets
        .iter()
        .zip(&found)
        .map(|(target, dir)| {
            let detected = dir.as_deref().map(|d| format!("detected ({})", tilde(d)));
            [detected, target.note(global).map(str::to_string)]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join("; ")
        })
        .collect();
    let items: Vec<(&str, &str)> = targets
        .iter()
        .zip(&hints)
        .map(|(t, hint)| (t.label(), hint.as_str()))
        .collect();
    let mut preselected: Vec<bool> = found.iter().map(Option::is_some).collect();
    if !preselected.contains(&true)
        && let Some(claude) = targets.iter().position(|t| *t == InitTarget::Claude)
    {
        preselected[claude] = true;
    }
    let question = if global {
        "Which agents should RTK set up for your user account?"
    } else {
        "Which agents should RTK set up in this project?"
    };
    println!();
    let picked = match crate::core::ask::pick_many(question, &items, &preselected)? {
        Some(picked) if !picked.is_empty() => picked,
        _ => {
            let scope = if global { " -g" } else { "" };
            println!("Nothing set up. Pick one directly with `rtk init{scope} --agent <name>`.");
            return Ok(1);
        }
    };

    let claude_picked = picked.iter().any(|&i| targets[i] == InitTarget::Claude);
    #[cfg(feature = "engine")]
    let Some(code) = guided_pipeline_step(pipeline, global, patch_mode, ctx, claude_picked) else {
        let scope = if global { " -g" } else { "" };
        println!("Nothing set up. Pick one directly with `rtk init{scope} --agent <name>`.");
        return Ok(1);
    };
    #[cfg(not(feature = "engine"))]
    let code = 0;

    let mut shared_path = false;
    let mut failed: Vec<&str> = Vec::new();
    let several = picked.len() > 1;
    let picked_mode = if patch_mode == PatchMode::Ask {
        PatchMode::Picked
    } else {
        patch_mode
    };
    for target in picked.into_iter().map(|i| targets[i]) {
        if several {
            use colored::Colorize;
            println!("\n{}", format!("▸ {}", target.label()).bold());
        }
        match install(target, global, hook_only, picked_mode, ctx) {
            Ok(shared) => shared_path |= shared,
            Err(e) => {
                eprintln!("rtk: {} setup failed: {e:#}", target.label());
                failed.push(target.label());
            }
        }
    }
    if shared_path {
        super::finalize_filter_trust(global, ctx.dry_run, filter_trust)?;
    }
    if !failed.is_empty() {
        anyhow::bail!("setup failed for {}", failed.join(", "));
    }
    #[cfg(feature = "engine")]
    if !claude_picked {
        super::offer_daemon_without_claude(global, picked_mode, ctx);
    }
    #[cfg(not(feature = "engine"))]
    let _ = claude_picked;
    super::warn_if_rtk_missing(ctx.dry_run);
    super::ask_telemetry_consent(ctx.dry_run)?;
    if code == 0 {
        super::print_pro_line(ctx.dry_run);
    }
    Ok(code)
}

fn install(
    target: InitTarget,
    global: bool,
    hook_only: bool,
    patch_mode: PatchMode,
    ctx: InitContext,
) -> Result<bool> {
    let shared = |claude: bool,
                  opencode: bool,
                  cursor: bool,
                  windsurf: bool,
                  cline: bool,
                  codex: bool,
                  hook_only: bool| {
        super::run(
            global, claude, opencode, cursor, windsurf, cline, false, hook_only, codex, patch_mode,
            ctx,
        )
        .map(|()| true)
    };
    match target {
        InitTarget::Claude => shared(true, false, false, false, false, false, hook_only),
        InitTarget::OpenCode => shared(false, true, false, false, false, false, false),
        InitTarget::Cursor => shared(false, false, true, false, false, false, false),
        InitTarget::Windsurf => shared(false, false, false, true, false, false, false),
        InitTarget::Cline => shared(false, false, false, false, true, false, false),
        InitTarget::Codex => shared(false, false, false, false, false, true, false),
        InitTarget::Gemini => super::run_gemini(global, hook_only, patch_mode, ctx).map(|()| false),
        InitTarget::Copilot if global => super::run_copilot_global(ctx).map(|()| false),
        InitTarget::Copilot => super::run_copilot(ctx).map(|()| false),
        InitTarget::Pi => {
            super::run_pi_mode_with_patch_mode(global, patch_mode, ctx).map(|()| false)
        }
        InitTarget::Omp => {
            super::run_omp_mode_with_patch_mode(global, patch_mode, ctx).map(|()| false)
        }
        InitTarget::Trae => super::run_trae_mode(global, ctx).map(|()| false),
        InitTarget::Wissetty => super::run_wissetty_mode(global, ctx).map(|()| false),
        InitTarget::Kilocode => super::run_kilocode_mode(ctx).map(|()| false),
        InitTarget::Kimi => super::run_kimi_mode(ctx).map(|()| false),
        InitTarget::Antigravity => super::run_antigravity_mode(global, ctx).map(|()| false),
        InitTarget::Hermes => super::run_hermes_mode(ctx).map(|()| false),
        InitTarget::Droid => super::run_droid_mode(global, ctx).map(|()| false),
        InitTarget::Vibe => {
            super::run_vibe_mode(global, hook_only, patch_mode, ctx).map(|()| false)
        }
    }
}

fn tilde(path: &Path) -> String {
    match user_dirs::home().and_then(|home| path.strip_prefix(&home).ok().map(Path::to_path_buf)) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

#[cfg(feature = "engine")]
fn onramp_disabled() -> bool {
    crate::core::user_env::var("RTK_ONRAMP_DISABLED").as_deref() == Some("1")
}

#[cfg(feature = "engine")]
fn can_ask(patch_mode: PatchMode, ctx: InitContext) -> bool {
    matches!(patch_mode, PatchMode::Ask)
        && !ctx.dry_run
        && crate::core::ask::interactive()
        && !crate::core::ask::in_ci()
}

#[cfg(feature = "engine")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum PipelineScope {
    User,
    Project,
}

#[cfg(feature = "engine")]
impl PipelineScope {
    fn of(global: bool) -> Self {
        if global { Self::User } else { Self::Project }
    }

    fn dir(self) -> Option<PathBuf> {
        match self {
            Self::User => crate::core::pipeline_config::user_pipelines_dir(),
            Self::Project => Some(crate::core::pipeline_config::project_pipelines_dir()),
        }
    }

    fn single_file(self) -> Option<PathBuf> {
        match self {
            Self::User => crate::core::pipeline_config::user_pipeline_path(),
            Self::Project => Some(crate::core::pipeline_config::project_pipeline_path()),
        }
    }

    fn init(self) -> &'static str {
        match self {
            Self::User => "rtk init -g",
            Self::Project => "rtk init",
        }
    }

    fn install_dir(self) -> crate::core::pipeline_cmd::InstallDir {
        match self {
            Self::User => crate::core::pipeline_cmd::InstallDir::User,
            Self::Project => crate::core::pipeline_cmd::InstallDir::Project,
        }
    }
}

#[cfg(feature = "engine")]
pub fn pipeline_step_or_warn(
    choice: Option<&str>,
    global: bool,
    patch_mode: PatchMode,
    ctx: InitContext,
    claude: bool,
) -> i32 {
    guided_pipeline_step(choice, global, patch_mode, ctx, claude).unwrap_or(0)
}

#[cfg(feature = "engine")]
fn guided_pipeline_step(
    choice: Option<&str>,
    global: bool,
    patch_mode: PatchMode,
    ctx: InitContext,
    claude: bool,
) -> Option<i32> {
    match pipeline_step(choice, PipelineScope::of(global), patch_mode, ctx, claude) {
        Ok(code) => code,
        Err(e) => {
            use colored::Colorize;
            eprintln!(
                "{}",
                format!("rtk: the pipeline was not changed: {e:#}").yellow()
            );
            Some(1)
        }
    }
}

#[cfg(feature = "engine")]
fn pipeline_step(
    choice: Option<&str>,
    scope: PipelineScope,
    patch_mode: PatchMode,
    ctx: InitContext,
    claude: bool,
) -> Result<Option<i32>> {
    use crate::core::pipeline_catalog::{self, Origin};
    let deps = DepsAsk {
        ask: can_ask(patch_mode, ctx),
        claude,
    };
    if let Some(name) = choice {
        let catalog = catalog_for(ctx);
        if catalog.origin == Origin::Missing {
            anyhow::bail!(
                "--pipeline {name}: the pipeline catalog ({}) could not be reached and no earlier copy is saved",
                pipeline_catalog::CATALOG_URL
            );
        }
        let Some(entry) = pipeline_catalog::find(&catalog.entries, name) else {
            let names: Vec<&str> = catalog.entries.iter().map(|e| e.name.as_str()).collect();
            anyhow::bail!(
                "--pipeline {name}: not a reviewed pipeline. Reviewed: {} ({})",
                names.join(", "),
                pipeline_catalog::CATALOG_PAGE
            );
        };
        if let Some(note) = entry.note() {
            use colored::Colorize;
            println!("  {}", format!("! {} · {note}", entry.name).yellow());
        }
        return switch_pipeline(entry, &catalog.entries, scope, ctx, deps).map(Some);
    }
    if !can_ask(patch_mode, ctx) || onramp_disabled() {
        return Ok(Some(0));
    }
    let catalog = catalog_for(ctx);
    pipeline_menu(&catalog, scope, ctx, deps)
}

#[cfg(feature = "engine")]
fn catalog_for(ctx: InitContext) -> crate::core::pipeline_catalog::Catalog {
    if ctx.dry_run {
        crate::core::pipeline_catalog::load_without_saving()
    } else {
        crate::core::pipeline_catalog::load()
    }
}

#[cfg(feature = "engine")]
enum Row<'a> {
    Keep,
    Global,
    Entry(&'a crate::core::pipeline_catalog::Entry),
}

#[cfg(feature = "engine")]
fn pipeline_menu(
    catalog: &crate::core::pipeline_catalog::Catalog,
    scope: PipelineScope,
    ctx: InitContext,
    deps: DepsAsk,
) -> Result<Option<i32>> {
    use crate::core::pipeline_catalog::{self, DEFAULT_PIPELINE, Origin};
    println!();
    if catalog.entries.is_empty() {
        let mine = !custom_pipelines(&[], scope).is_empty();
        let now = match (mine, scope) {
            (true, _) => "Pipeline unchanged".to_string(),
            (false, PipelineScope::User) => format!("Pipeline: {DEFAULT_PIPELINE}, RTK's default"),
            (false, PipelineScope::Project) => "This project uses your global setup".to_string(),
        };
        println!(
            "  {now}. The catalog at {} could not be reached;",
            pipeline_catalog::CATALOG_PAGE
        );
        println!(
            "  pick another later with `{} --pipeline <name>`.",
            scope.init()
        );
        return Ok(Some(0));
    }
    let mut entries: Vec<&pipeline_catalog::Entry> = catalog.entries.iter().collect();
    entries.sort_by_key(|e| !e.is_default());
    if scope == PipelineScope::Project {
        entries.retain(|e| !e.is_default());
    }
    let installed = catalog_installs(&catalog.entries, scope);
    let custom = custom_pipelines(&installed, scope);
    let nothing_here = installed.is_empty() && custom.is_empty();
    let is_current = |e: &pipeline_catalog::Entry| {
        installed.iter().any(|(_, id)| *id == e.id) || (e.is_default() && nothing_here)
    };

    let offline = match catalog.origin {
        Origin::Cached => {
            "\n  The site could not be reached: this is the list saved on this computer."
        }
        Origin::Shipped => {
            "\n  The site could not be reached: this is the list shipped with this rtk."
        }
        Origin::Live | Origin::Missing => "",
    };
    let asked = match scope {
        PipelineScope::User => "Which pipeline should RTK run?",
        PipelineScope::Project => "Which pipeline should RTK run in this project?",
    };
    let question = format!(
        "  {asked} (reviewed at {},\n  installed pinned to the reviewed commit){offline}",
        pipeline_catalog::CATALOG_PAGE
    );

    let mut rows: Vec<Row> = Vec::new();
    let mut labels: Vec<String> = Vec::new();
    let mut hints: Vec<String> = Vec::new();
    if !custom.is_empty() {
        rows.push(Row::Keep);
        labels.push("Keep my pipelines".to_string());
        hints.push(format!("current · {}", custom.join(", ")));
    }
    if scope == PipelineScope::Project {
        rows.push(Row::Global);
        labels.push("Use my global setup".to_string());
        let global = global_setup(&catalog.entries);
        hints.push(if nothing_here {
            format!("current · {global}")
        } else {
            global
        });
    }
    for e in &entries {
        let mut parts: Vec<String> = Vec::new();
        if is_current(e) {
            parts.push("current".to_string());
        }
        if let Some(saves) = e.saves() {
            parts.push(saves);
        }
        parts.push(e.needs());
        if let Some(note) = e.note() {
            parts.push(note);
        }
        rows.push(Row::Entry(e));
        labels.push(e.name.clone());
        hints.push(parts.join(" · "));
    }
    let label_width = labels.iter().map(|l| l.chars().count()).max().unwrap_or(0);
    for label in &mut labels {
        let pad = label_width - label.chars().count();
        label.push_str(&" ".repeat(pad));
    }
    let items: Vec<(&str, &str)> = labels
        .iter()
        .zip(&hints)
        .map(|(l, h)| (l.as_str(), h.as_str()))
        .collect();
    let default = rows
        .iter()
        .position(|row| match row {
            Row::Keep => true,
            Row::Global => nothing_here,
            Row::Entry(e) => custom.is_empty() && is_current(e),
        })
        .unwrap_or(0);
    let Some(choice) = crate::core::ask::choose(&question, &items, default)? else {
        return Ok(None);
    };
    match rows[choice] {
        Row::Keep => {
            println!("  Pipeline unchanged.");
            Ok(Some(0))
        }
        Row::Global => {
            if ctx.dry_run {
                for (name, _) in &installed {
                    println!("[dry-run] would turn off pipeline {name} (moved to {name}.toml.bak)");
                }
                return Ok(Some(0));
            }
            turn_off(&installed, &catalog.entries, scope)?;
            if custom.is_empty() {
                println!("  This project uses your global setup.");
            } else {
                println!(
                    "  Still on in this project: {} (your own files, left as they are).",
                    custom.join(", ")
                );
                println!(
                    "  Your global setup handles the rest; move them out of .rtk/ to use only your global setup."
                );
            }
            Ok(Some(0))
        }
        Row::Entry(entry) => switch_pipeline(entry, &catalog.entries, scope, ctx, deps).map(Some),
    }
}

#[cfg(feature = "engine")]
fn global_setup(entries: &[crate::core::pipeline_catalog::Entry]) -> String {
    let installed = catalog_installs(entries, PipelineScope::User);
    let mut names: Vec<String> = installed
        .iter()
        .map(|(name, id)| {
            entries
                .iter()
                .find(|e| e.id == *id)
                .map_or_else(|| name.clone(), |e| e.name.clone())
        })
        .collect();
    names.extend(custom_pipelines(&installed, PipelineScope::User));
    if names.is_empty() {
        names.push(crate::core::pipeline_catalog::DEFAULT_PIPELINE.to_string());
    }
    names.join(", ")
}

#[cfg(feature = "engine")]
fn toml_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    read.filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("toml"))
        .collect()
}

#[cfg(feature = "engine")]
fn catalog_installs(
    entries: &[crate::core::pipeline_catalog::Entry],
    scope: PipelineScope,
) -> Vec<(String, String)> {
    let Some(dir) = scope.dir() else {
        return Vec::new();
    };
    let mut out: Vec<(String, String)> = toml_files(&dir)
        .into_iter()
        .filter_map(|p| {
            let name = p.file_stem()?.to_str()?.to_string();
            let key = crate::core::pipeline_remote::ledger_key(&p)?;
            let origin = crate::core::pipeline_remote::install_origin(&key)?;
            let entry = entries.iter().find(|e| e.canonical() == origin.source)?;
            Some((name, entry.id.clone()))
        })
        .collect();
    out.sort();
    out
}

#[cfg(feature = "engine")]
fn custom_pipelines(catalog: &[(String, String)], scope: PipelineScope) -> Vec<String> {
    let mut out = Vec::new();
    if scope.single_file().is_some_and(|p| p.exists()) {
        out.push(crate::core::constants::PIPELINE_TOML.to_string());
    }
    if let Some(dir) = scope.dir() {
        let mut names: Vec<String> = toml_files(&dir)
            .into_iter()
            .filter_map(|p| p.file_stem()?.to_str().map(str::to_string))
            .filter(|name| !catalog.iter().any(|(n, _)| n == name))
            .collect();
        names.sort();
        out.extend(names);
    }
    out
}

#[cfg(feature = "engine")]
fn switch_pipeline(
    entry: &crate::core::pipeline_catalog::Entry,
    entries: &[crate::core::pipeline_catalog::Entry],
    scope: PipelineScope,
    ctx: InitContext,
    deps: DepsAsk,
) -> Result<i32> {
    let code = install_catalog_pipeline(entry, entries, scope, ctx)?;
    if code == 0 && !entry.is_default() {
        offer_dependencies(entry, entries, scope, ctx, deps)?;
    }
    Ok(code)
}

#[cfg(feature = "engine")]
#[derive(Clone, Copy)]
struct DepsAsk {
    ask: bool,
    claude: bool,
}

#[cfg(feature = "engine")]
fn offer_dependencies(
    entry: &crate::core::pipeline_catalog::Entry,
    entries: &[crate::core::pipeline_catalog::Entry],
    scope: PipelineScope,
    ctx: InitContext,
    deps: DepsAsk,
) -> Result<()> {
    let Some(name) = catalog_installs(entries, scope)
        .into_iter()
        .find(|(_, id)| *id == entry.id)
        .map(|(name, _)| name)
    else {
        return Ok(());
    };
    let Some(file) = scope.dir().map(|d| d.join(format!("{name}.toml"))) else {
        return Ok(());
    };
    let settings = match (deps.claude, scope) {
        (false, _) => None,
        (true, PipelineScope::User) => super::resolve_claude_dir()
            .ok()
            .map(|d| d.join(crate::hooks::constants::SETTINGS_JSON)),
        (true, PipelineScope::Project) => Some(super::claude::project_local_settings()),
    };
    let changed = matches_ledger(&file) != Some(true);
    super::dependency::offer(
        &entry.name,
        &file,
        super::dependency::Offer {
            changed,
            ask: deps.ask,
            claude_settings: settings.as_deref(),
            init: scope.init(),
            reviewed_sha: entry.sha.as_deref(),
            ctx,
        },
    )
}

#[cfg(feature = "engine")]
fn matches_ledger(file: &std::path::Path) -> Option<bool> {
    let content = crate::core::pipeline_remote::ledger_key(file)
        .and_then(|key| crate::core::pipeline_remote::install_origin(&key))
        .and_then(|origin| origin.content)?;
    let text = std::fs::read_to_string(file).ok()?;
    Some(crate::core::pipeline_remote::content_digest(&text) == content)
}

#[cfg(feature = "engine")]
fn install_catalog_pipeline(
    entry: &crate::core::pipeline_catalog::Entry,
    entries: &[crate::core::pipeline_catalog::Entry],
    scope: PipelineScope,
    ctx: InitContext,
) -> Result<i32> {
    use crate::core::pipeline_cmd::Added;
    let installed = catalog_installs(entries, scope);
    let others: Vec<(String, String)> = installed
        .iter()
        .filter(|(_, id)| *id != entry.id)
        .cloned()
        .collect();
    let already = installed
        .iter()
        .find(|(_, id)| *id == entry.id)
        .map(|(name, _)| name.clone());
    let Some(source) = entry.source() else {
        anyhow::bail!("{} has no pinned install source", entry.name);
    };
    if ctx.dry_run {
        for (name, _) in &others {
            println!("[dry-run] would turn off pipeline {name} (moved to {name}.toml.bak)");
        }
        if already.is_none() && !entry.is_default() {
            println!("[dry-run] would install pipeline {} ({source})", entry.name);
        }
        return Ok(0);
    }
    if entry.is_default() {
        turn_off(&others, entries, scope)?;
        match scope {
            PipelineScope::User => println!(
                "  Pipeline: {}, RTK's default. Nothing to install.",
                entry.name
            ),
            PipelineScope::Project => println!("  This project uses your global setup."),
        }
        return Ok(0);
    }
    if let Some(name) = already {
        let file = scope.dir().map(|dir| dir.join(format!("{name}.toml")));
        let installed_sha = file
            .as_deref()
            .and_then(crate::core::pipeline_remote::ledger_key)
            .and_then(|key| crate::core::pipeline_remote::install_origin(&key))
            .and_then(|origin| origin.sha);
        let outdated = entry.sha.is_some() && installed_sha != entry.sha;
        if outdated {
            match crate::core::pipeline_cmd::install_from_init(source, scope.install_dir())
                .map_err(|e| not_installed(entry, scope, &e))?
            {
                Added::Live | Added::Kept => {}
                Added::Code(_) => anyhow::bail!("pipeline {} was not updated", entry.name),
            }
        } else {
            println!("  Pipeline: {} (already installed)", entry.name);
        }
        turn_off(&others, entries, scope)?;
        return Ok(0);
    }
    match crate::core::pipeline_cmd::install_from_init(source, scope.install_dir())
        .map_err(|e| not_installed(entry, scope, &e))?
    {
        Added::Live | Added::Kept => {
            turn_off(&others, entries, scope)?;
            Ok(0)
        }
        Added::Code(_) => anyhow::bail!("pipeline {} was not installed", entry.name),
    }
}

#[cfg(feature = "engine")]
fn not_installed(
    entry: &crate::core::pipeline_catalog::Entry,
    scope: PipelineScope,
    e: &anyhow::Error,
) -> anyhow::Error {
    anyhow::anyhow!(
        "{} could not be installed ({}); run `{}` again to retry",
        entry.name,
        e.root_cause(),
        scope.init()
    )
}

#[cfg(feature = "engine")]
fn turn_off(
    pipelines: &[(String, String)],
    entries: &[crate::core::pipeline_catalog::Entry],
    scope: PipelineScope,
) -> Result<()> {
    let Some(dir) = scope.dir() else {
        return Ok(());
    };
    for (name, id) in pipelines {
        let path = dir.join(format!("{name}.toml"));
        let backup = crate::core::pipeline_config::backup_path(&dir, name);
        std::fs::rename(&path, &backup)
            .map_err(|e| anyhow::anyhow!("move {} to {}: {e}", path.display(), backup.display()))?;
        let readd = entries
            .iter()
            .find(|e| e.id == *id)
            .map_or(id.as_str(), |e| e.name.as_str());
        println!(
            "  Turned off pipeline {name}: its file is now {} (re-add: {} --pipeline {readd})",
            tilde(&backup),
            scope.init()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_agent_has_at_least_one_scope() {
        for target in ALL {
            assert!(
                target.supports(true) || target.supports(false),
                "{target:?}"
            );
        }
    }

    #[test]
    fn scope_rules_match_the_existing_guards() {
        assert!(!InitTarget::Kilocode.supports(true));
        assert!(!InitTarget::Kimi.supports(true));
        assert!(!InitTarget::Gemini.supports(false));
        assert!(!InitTarget::Vibe.supports(false));
        assert!(!InitTarget::Cursor.supports(false));
        assert!(!InitTarget::OpenCode.supports(false));
        assert!(!InitTarget::Windsurf.supports(false));
        assert!(!InitTarget::Hermes.supports(false));
        assert!(InitTarget::Claude.supports(true) && InitTarget::Claude.supports(false));
    }

    #[test]
    fn a_gemini_folder_holding_only_antigravity_files_is_not_gemini_cli() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(tmp.path().join("antigravity")).expect("antigravity");
        std::fs::create_dir(tmp.path().join("config")).expect("config");
        std::fs::write(tmp.path().join("GEMINI.md"), "rules").expect("rules");
        assert!(!holds_more_than_antigravity(tmp.path()));
        std::fs::write(tmp.path().join("settings.json"), "{}").expect("settings");
        assert!(holds_more_than_antigravity(tmp.path()));
    }

    #[test]
    fn windsurf_says_where_a_global_run_writes() {
        assert!(InitTarget::Windsurf.note(true).is_some());
        assert!(InitTarget::Windsurf.note(false).is_none());
        assert!(InitTarget::Claude.note(true).is_none());
    }

    #[test]
    fn guided_menu_only_for_bare_interactive_ask_runs() {
        assert!(!guided_allowed(true, PatchMode::Ask, false));
        assert!(!guided_allowed(false, PatchMode::Auto, false));
        assert!(!guided_allowed(false, PatchMode::Skip, false));
        assert!(!guided_allowed(false, PatchMode::Ask, true));
    }
}
