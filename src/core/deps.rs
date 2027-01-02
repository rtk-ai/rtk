//! Local services a pipeline declares under `[dependency.<name>]`. Only
//! `rtk init` installs one, after a yes in a terminal: the pinned npm packages
//! go into rtk's data folder with `npm ci --ignore-scripts`, and the service
//! is registered as a user service (launchd on macOS, systemd --user on Linux)
//! so it runs at every login. Nothing at tool-call time reads, starts or stops
//! it. `rtk init -g --uninstall` removes the service and keeps the files.

use crate::core::process::command_for;
use crate::core::user_dirs;
use anyhow::{Context, Result};
use rtk_engine::pipeline::{DependencyDef, NpmDef, UpstreamDef};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

const MARKER: &str = ".rtk-dependency.json";
const LOG: &str = "service.log";
const NODE_PROBE: Duration = Duration::from_secs(3);

#[derive(Debug)]
pub struct Busy(pub String);

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "another rtk init is installing {} right now", self.0)
    }
}

impl std::error::Error for Busy {}

fn forwarded(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

fn passed_env() -> Vec<(&'static str, OsString)> {
    [
        ("HOME", forwarded("HOME")),
        ("USER", forwarded("USER")),
        ("LOGNAME", forwarded("LOGNAME")),
        ("LANG", forwarded("LANG")),
        ("LC_ALL", forwarded("LC_ALL")),
        ("TMPDIR", forwarded("TMPDIR")),
        ("XDG_CACHE_HOME", forwarded("XDG_CACHE_HOME")),
        ("HTTPS_PROXY", forwarded("HTTPS_PROXY")),
        ("https_proxy", forwarded("https_proxy")),
        ("HTTP_PROXY", forwarded("HTTP_PROXY")),
        ("http_proxy", forwarded("http_proxy")),
        ("NO_PROXY", forwarded("NO_PROXY")),
        ("no_proxy", forwarded("no_proxy")),
        ("SSL_CERT_FILE", forwarded("SSL_CERT_FILE")),
        ("SSL_CERT_DIR", forwarded("SSL_CERT_DIR")),
        ("NODE_EXTRA_CA_CERTS", forwarded("NODE_EXTRA_CA_CERTS")),
    ]
    .into_iter()
    .filter_map(|(name, value)| value.map(|v| (name, v)))
    .collect()
}

fn npm_env(key_envs: &[String], node: &Path) -> Vec<(OsString, OsString)> {
    let kept = npmrc_references(node);
    crate::core::user_env::vars_os()
        .into_iter()
        .filter(|(name, _)| {
            let upper = name.to_string_lossy().to_ascii_uppercase();
            kept.contains(&upper)
                || !(agent_secret(&upper)
                    || key_envs.iter().any(|key| key.eq_ignore_ascii_case(&upper)))
        })
        .collect()
}

fn script_env(user_config: &Path, global_config: &Path) -> Vec<(OsString, OsString)> {
    let mut env = vec![
        ("HOME", forwarded("HOME")),
        ("TMPDIR", forwarded("TMPDIR")),
        ("LANG", forwarded("LANG")),
        ("LC_ALL", forwarded("LC_ALL")),
    ];
    if cfg!(windows) {
        env.extend([
            ("SystemRoot", forwarded("SystemRoot")),
            ("ComSpec", forwarded("ComSpec")),
            ("PATHEXT", forwarded("PATHEXT")),
            ("USERPROFILE", forwarded("USERPROFILE")),
            ("APPDATA", forwarded("APPDATA")),
            ("LOCALAPPDATA", forwarded("LOCALAPPDATA")),
            ("TEMP", forwarded("TEMP")),
            ("TMP", forwarded("TMP")),
        ]);
    }
    env.into_iter()
        .filter_map(|(name, value)| value.map(|value| (OsString::from(name), value)))
        .chain([
            (
                OsString::from("npm_config_userconfig"),
                user_config.as_os_str().to_owned(),
            ),
            (
                OsString::from("npm_config_globalconfig"),
                global_config.as_os_str().to_owned(),
            ),
        ])
        .collect()
}

fn agent_secret(upper: &str) -> bool {
    const PREFIXES: [&str; 11] = [
        "ANTHROPIC_",
        "OPENAI_",
        "AZURE_OPENAI_",
        "CLAUDE_CODE_",
        "GEMINI_",
        "MISTRAL_",
        "GROQ_",
        "DEEPSEEK_",
        "OPENROUTER_",
        "XAI_",
        "COHERE_",
    ];
    const SUFFIXES: [&str; 3] = ["_API_KEY", "_AUTH_TOKEN", "_OAUTH_TOKEN"];
    PREFIXES.iter().any(|p| upper.starts_with(p))
        || SUFFIXES.iter().any(|s| upper.ends_with(s))
        || matches!(
            upper,
            "GITHUB_TOKEN" | "GH_TOKEN" | "COPILOT_GITHUB_TOKEN" | "AWS_BEARER_TOKEN_BEDROCK"
        )
}

fn npm_setting(name: &str) -> Option<OsString> {
    crate::core::user_env::vars_os()
        .into_iter()
        .find(|(key, _)| key.to_string_lossy().eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
        .filter(|value| !value.is_empty())
}

fn npmrc_references(node: &Path) -> Vec<String> {
    let user = npm_setting("npm_config_userconfig")
        .map(PathBuf::from)
        .or_else(|| user_dirs::home().map(|home| home.join(".npmrc")));
    let prefix = npm_setting("npm_config_prefix")
        .map(PathBuf::from)
        .or_else(|| {
            let bin = node.parent()?;
            if cfg!(windows) {
                Some(bin.to_path_buf())
            } else {
                bin.parent().map(Path::to_path_buf)
            }
        });
    let global = npm_setting("npm_config_globalconfig")
        .map(PathBuf::from)
        .or_else(|| prefix.map(|dir| dir.join("etc").join("npmrc")));
    [user, global]
        .into_iter()
        .flatten()
        .filter_map(|file| std::fs::read_to_string(file).ok())
        .flat_map(|text| referenced_names(&text))
        .collect()
}

fn referenced_names(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        rest = &rest[start + 2..];
        let Some(end) = rest.find('}') else {
            break;
        };
        let name = rest[..end].trim_end_matches('?');
        if !name.is_empty() {
            names.push(name.to_ascii_uppercase());
        }
        rest = &rest[end + 1..];
    }
    names
}

fn npm_failure(log: &Path) -> String {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    let errors: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("npm error") || line.starts_with("npm ERR!"))
        .filter(|line| !line.contains("A complete log of this run"))
        .take(8)
        .collect();
    let lines = if errors.is_empty() {
        let tail: Vec<&str> = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect();
        tail[tail.len().saturating_sub(3)..].to_vec()
    } else {
        errors
    };
    crate::core::utils::sanitize_for_terminal(&lines.join("\n  "))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Service {
    Launchd(PathBuf),
    Systemd(PathBuf),
    Manual(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub dir: PathBuf,
    pub service: Service,
}

pub fn root() -> Option<PathBuf> {
    user_dirs::data().map(|d| d.join("dependencies"))
}

pub fn dir(name: &str) -> Option<PathBuf> {
    root().map(|r| r.join(name))
}

pub fn fingerprint(def: &DependencyDef) -> String {
    let mut def = def.clone();
    def.line = None;
    crate::core::pipeline_remote::content_digest(&format!("{def:?}"))
}

pub fn installed_fingerprint(name: &str) -> Option<String> {
    let marker = std::fs::read_to_string(dir(name)?.join(MARKER)).ok()?;
    let value: serde_json::Value = serde_json::from_str(&marker).ok()?;
    value["fingerprint"].as_str().map(str::to_string)
}

pub fn unusable(def: &DependencyDef) -> Option<String> {
    if !def.unknown.is_empty() {
        return Some(format!(
            "its recipe uses keys this rtk does not know: {}",
            def.unknown.join(", ")
        ));
    }
    def.npm
        .is_none()
        .then(|| "its recipe names no installer this rtk knows".to_string())
}

pub fn key_envs(def: &DependencyDef, upstreams: &BTreeMap<String, UpstreamDef>) -> Vec<String> {
    let Some(listen) = def.listen.as_deref().map(loopback) else {
        return Vec::new();
    };
    let mut keys: Vec<String> = upstreams
        .values()
        .filter(|u| {
            u.base_url
                .as_deref()
                .and_then(authority)
                .is_some_and(|a| loopback(a) == listen)
        })
        .filter_map(|u| u.api_key_env.clone())
        .collect();
    keys.sort();
    keys.dedup();
    keys
}

fn authority(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("http://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    (!authority.is_empty() && !authority.contains('@')).then_some(authority)
}

fn loopback(address: &str) -> String {
    address.replacen("localhost:", "127.0.0.1:", 1)
}

pub fn answers(def: &DependencyDef) -> bool {
    let Some(addr) = def.listen.as_deref().and_then(socket_addr) else {
        return false;
    };
    // nosemgrep: raw-socket-usage
    std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

fn socket_addr(listen: &str) -> Option<std::net::SocketAddr> {
    let (host, port) = listen.rsplit_once(':')?;
    let port: u16 = port.parse().ok()?;
    match host {
        "127.0.0.1" | "localhost" => Some(std::net::SocketAddr::from(([127, 0, 0, 1], port))),
        "[::1]" => Some(std::net::SocketAddr::from((
            std::net::Ipv6Addr::LOCALHOST,
            port,
        ))),
        _ => None,
    }
}

pub fn recipe_lines(name: &str, def: &DependencyDef) -> Vec<String> {
    let clean = crate::core::utils::sanitize_for_terminal;
    let mut out = vec![match &def.about {
        Some(about) => format!("{name}: {}", clean(about)),
        None => name.to_string(),
    }];
    if let Some(npm) = &def.npm {
        let locked =
            rtk_engine::pipeline::npm_lock_packages(&npm.lock, &npm.package, &npm.integrity)
                .unwrap_or_default();
        out.push(format!(
            "  installs: {} npm packages, each pinned by the sha512 in the pipeline file:",
            locked.len()
        ));
        for chunk in locked.chunks(4) {
            let names: Vec<String> = chunk
                .iter()
                .map(|p| format!("{}@{}", clean(&p.name), clean(&p.version)))
                .collect();
            out.push(format!("    {}", names.join(", ")));
        }
        let skipped: Vec<String> = locked
            .iter()
            .filter(|p| p.install_script && !npm.scripts.contains(&p.name))
            .map(|p| clean(&p.name))
            .collect();
        if !skipped.is_empty() {
            out.push(format!("  install scripts not run: {}", skipped.join(", ")));
        }
        if !npm.scripts.is_empty() {
            let named: Vec<String> = npm.scripts.iter().map(|s| clean(s)).collect();
            out.push(format!(
                "  runs the install script of: {}",
                named.join(", ")
            ));
        }
        if let Some(major) = npm.node {
            out.push(format!("  uses: your Node.js {major} or newer"));
        }
    }
    if !def.files.is_empty() {
        let files: Vec<String> = def.files.keys().map(|f| clean(f)).collect();
        out.push(format!(
            "  writes: {} (shipped in the pipeline file)",
            files.join(", ")
        ));
    }
    let run: Vec<String> = def.run.iter().map(|part| clean(part)).collect();
    out.push(format!(
        "  runs: {} on {}",
        run.join(" "),
        clean(def.listen.as_deref().unwrap_or_default())
    ));
    if !def.env.is_empty() {
        let vars: Vec<String> = def
            .env
            .iter()
            .map(|(key, value)| format!("{}={}", clean(key), clean(value)))
            .collect();
        out.push(format!("  env: {}", vars.join(", ")));
    }
    if let Some(needs) = &def.needs {
        out.push(format!("  needs: {} (as its author says)", clean(needs)));
    }
    if let Some(dir) = dir(name) {
        out.push(format!("  into: {}", dir.display()));
    }
    out
}

pub fn service_line(name: &str) -> String {
    match planned_service(name) {
        Service::Launchd(path) => format!(
            "  starts: now and at every login, as a launchd user agent ({})",
            path.display()
        ),
        Service::Systemd(path) => format!(
            "  starts: now and at every login, as a systemd user service ({})",
            path.display()
        ),
        Service::Manual(why) => {
            format!("  starts: not automatically ({why}); rtk prints the command")
        }
    }
}

fn label(name: &str) -> String {
    format!("app.rtk-ai.dependency.{name}")
}

fn unit_name(name: &str) -> String {
    format!("rtk-dependency-{name}.service")
}

fn planned_service(name: &str) -> Service {
    if cfg!(target_os = "macos") {
        return match launchd_file(name) {
            Some(plist) => Service::Launchd(plist),
            None => Service::Manual("no home folder".to_string()),
        };
    }
    if cfg!(target_os = "linux") {
        if !systemd_user_available() {
            return Service::Manual("no systemd user session here".to_string());
        }
        return match systemd_user_dir() {
            Some(dir) => Service::Systemd(dir.join(unit_name(name))),
            None => Service::Manual("no config folder".to_string()),
        };
    }
    Service::Manual("no user service manager rtk supports here".to_string())
}

fn systemd_user_dir() -> Option<PathBuf> {
    user_dirs::env_path("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| user_dirs::home().map(|h| h.join(".config")))
        .map(|c| c.join("systemd").join("user"))
}

fn systemd_user_available() -> bool {
    crate::core::utils::resolved_command("systemctl")
        .args(["--user", "show-environment"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub fn install(name: &str, def: &DependencyDef, key_envs: &[String]) -> Result<Installed> {
    if let Some(reason) = unusable(def) {
        anyhow::bail!("rtk cannot install {name}: {reason}");
    }
    let npm_def = def.npm.as_ref().context("no npm recipe")?;
    let root = root().context("no data folder for dependencies")?;
    std::fs::create_dir_all(&root).with_context(|| format!("create {}", root.display()))?;
    let _lock = lock(&root, name)?;
    let (node, _) = find_node(npm_def.node.unwrap_or(0)).with_context(|| match npm_def.node {
        Some(major) => format!("Node.js {major} or newer was not found"),
        None => "Node.js was not found".to_string(),
    })?;
    let staging = root.join(format!(".staging-{name}"));
    if staging.exists() {
        remove_inside_root(&staging)?;
    }
    std::fs::create_dir_all(&staging).with_context(|| format!("create {}", staging.display()))?;
    if let Err(e) = stage(name, &staging, def, npm_def, &node, key_envs) {
        let kept = root.join(format!(".failed-{name}.log"));
        let _ = std::fs::rename(staging.join(LOG), &kept);
        let _ = remove_inside_root(&staging);
        return Err(e.context(format!("the install log is {}", kept.display())));
    }
    let dir = root.join(name);
    let previous = root.join(format!(".previous-{name}"));
    if previous.exists() {
        remove_inside_root(&previous)?;
    }
    let kept = kept_service(name);
    remove_service(name);
    let had_previous = dir.exists();
    if had_previous && let Err(e) = std::fs::rename(&dir, &previous) {
        let _ = remove_inside_root(&staging);
        restore_service(name, kept);
        return Err(e).with_context(|| format!("move the old {name} aside"));
    }
    if let Err(e) = std::fs::rename(&staging, &dir) {
        let _ = remove_inside_root(&staging);
        if had_previous {
            let _ = std::fs::rename(&previous, &dir);
        }
        restore_service(name, kept);
        return Err(e).with_context(|| format!("put {name} in place"));
    }
    let service = match register(name, &dir, def, &node) {
        Ok(service) => service,
        Err(e) => {
            remove_service(name);
            let failed_log = root.join(format!(".failed-{name}.log"));
            let _ = std::fs::rename(dir.join(LOG), &failed_log);
            let _ = remove_inside_root(&dir);
            if had_previous {
                let _ = std::fs::rename(&previous, &dir);
            }
            restore_service(name, kept);
            return Err(e.context(format!("the install log is {}", failed_log.display())));
        }
    };
    if had_previous {
        let _ = remove_inside_root(&previous);
    }
    let marker = serde_json::json!({
        "name": name,
        "fingerprint": fingerprint(def),
        "key_envs": key_envs,
    });
    std::fs::write(dir.join(MARKER), format!("{marker}\n"))
        .with_context(|| format!("record the install of {name}"))?;
    Ok(Installed { dir, service })
}

fn lock(root: &Path, name: &str) -> Result<std::fs::File> {
    let path = root.join(format!(".lock-{name}"));
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(Busy(name.to_string()).into()),
        Err(std::fs::TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("lock {}", path.display()))
        }
    }
}

fn kept_service(name: &str) -> Option<(Service, String)> {
    let service = match launchd_file(name).filter(|p| p.is_file()) {
        Some(plist) => Service::Launchd(plist),
        None => Service::Systemd(systemd_user_dir()?.join(unit_name(name))),
    };
    let (Service::Launchd(path) | Service::Systemd(path)) = &service else {
        return None;
    };
    let text = std::fs::read_to_string(path).ok()?;
    Some((service, text))
}

fn restore_service(name: &str, kept: Option<(Service, String)>) {
    let Some((service, text)) = kept else {
        return;
    };
    let written = match &service {
        Service::Launchd(path) | Service::Systemd(path) => write_private(path, &text),
        Service::Manual(_) => return,
    };
    if written.is_err() || load(name, &service).is_err() {
        remove_service(name);
    }
}

fn stage(
    name: &str,
    dir: &Path,
    def: &DependencyDef,
    npm_def: &NpmDef,
    node: &Path,
    key_envs: &[String],
) -> Result<()> {
    for (file, text) in &def.files {
        if !rtk_engine::pipeline::dependency::valid_file_name(file)
            || rtk_engine::pipeline::dependency::INSTALLER_FILES
                .iter()
                .any(|own| own.eq_ignore_ascii_case(file))
        {
            anyhow::bail!("{file} is not a file a recipe may ship");
        }
        std::fs::write(dir.join(file), text).with_context(|| format!("write {file}"))?;
    }
    let (pkg_name, pkg_version) = npm_def
        .package
        .rsplit_once('@')
        .with_context(|| format!("{} names no version", npm_def.package))?;
    let own_name = format!("rtk-dependency-{name}");
    let manifest = serde_json::json!({
        "name": own_name,
        "private": true,
        "dependencies": { pkg_name: pkg_version },
    });
    std::fs::write(
        dir.join("package.json"),
        format!("{}\n", serde_json::to_string_pretty(&manifest)?),
    )
    .context("write package.json")?;
    let mut locked: serde_json::Value =
        serde_json::from_str(&npm_def.lock).context("read the recipe's npm lock")?;
    locked["name"] = own_name.clone().into();
    if let Some(top) = locked
        .pointer_mut("/packages/")
        .and_then(|v| v.as_object_mut())
    {
        top.insert("name".to_string(), own_name.into());
    }
    std::fs::write(
        dir.join("package-lock.json"),
        format!("{}\n", serde_json::to_string_pretty(&locked)?),
    )
    .context("write package-lock.json")?;
    let bin = node.parent().context("node has no folder")?;
    let npm = bin.join(if cfg!(windows) { "npm.cmd" } else { "npm" });
    if !npm.is_file() {
        anyhow::bail!("npm was not found next to {}", node.display());
    }
    let path = std::env::join_paths(std::iter::once(bin.to_path_buf()).chain(
        std::env::split_paths(&forwarded("PATH").unwrap_or_default()),
    ))
    .context("build PATH for npm")?;
    let npm_run = |args: &[&str], what: &str, env: Vec<(OsString, OsString)>| -> Result<()> {
        let mut command = command_for(&npm)?;
        command.env_clear().envs(env);
        let log = || {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join(LOG))
        };
        let status = command
            .args(args)
            .args(["--no-audit", "--no-fund", "--loglevel=error"])
            .current_dir(dir)
            .env("PATH", &path)
            .stdin(Stdio::null())
            .stdout(log().context("open the install log")?)
            .stderr(log().context("open the install log")?)
            .status()
            .with_context(|| format!("run {}", npm.display()))?;
        if !status.success() {
            anyhow::bail!(
                "{what} failed ({status}):\n  {}",
                npm_failure(&dir.join(LOG))
            );
        }
        Ok(())
    };
    npm_run(
        &["ci", "--ignore-scripts"],
        &format!("npm ci {}", npm_def.package),
        npm_env(key_envs, node),
    )?;
    if npm_def.scripts.is_empty() {
        return Ok(());
    }
    let user_config = dir.join(".rtk-empty-npmrc");
    let global_config = dir.join(".rtk-empty-global-npmrc");
    for file in [&user_config, &global_config] {
        std::fs::write(file, "").context("write an empty npm config")?;
    }
    let built = npm_def.scripts.iter().try_for_each(|script| {
        npm_run(
            &["rebuild", script.as_str(), "--foreground-scripts"],
            &format!("the install script of {script}"),
            script_env(&user_config, &global_config),
        )
    });
    for file in [&user_config, &global_config] {
        // nosemgrep: filesystem-deletion -- the empty npm config rtk wrote for this step
        let _ = std::fs::remove_file(file);
    }
    built
}

fn service_env(def: &DependencyDef, node: &Path) -> Vec<(String, String)> {
    let mut path = vec![node.parent().map(Path::to_path_buf).unwrap_or_default()];
    for dir in ["/usr/bin", "/bin"].map(PathBuf::from) {
        if !path.contains(&dir) {
            path.push(dir);
        }
    }
    let path = std::env::join_paths(path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "/usr/bin:/bin".to_string());
    let mut env: BTreeMap<String, String> = passed_env()
        .into_iter()
        .map(|(name, value)| (name.to_string(), value.to_string_lossy().into_owned()))
        .collect();
    env.insert("PATH".to_string(), path);
    env.extend(def.env.clone());
    env.into_iter().collect()
}

fn program_args(dir: &Path, def: &DependencyDef, node: &Path) -> Vec<String> {
    let mut args = Vec::new();
    for (i, part) in def.run.iter().enumerate() {
        let local = dir.join(part);
        let shipped = Path::new(part).is_relative()
            && Path::new(part)
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
            && local.is_file();
        let value = if i == 0 && part == "node" {
            node.to_path_buf()
        } else if i == 0 && !shipped {
            dir.join("node_modules").join(".bin").join(part)
        } else if shipped {
            local
        } else {
            PathBuf::from(part)
        };
        args.push(value.to_string_lossy().into_owned());
    }
    args
}

pub fn manual_command(dir: &Path, def: &DependencyDef) -> String {
    let node = find_node(0)
        .map(|(n, _)| n)
        .unwrap_or_else(|| PathBuf::from("node"));
    let args = program_args(dir, def, &node);
    if cfg!(windows) {
        powershell_command(dir, &def.env, &args)
    } else {
        sh_command(dir, &def.env, &args)
    }
}

fn plain_word(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+:,./-".contains(c))
}

fn sh_quote(text: &str) -> String {
    if plain_word(text) {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

fn sh_command(dir: &Path, env: &BTreeMap<String, String>, args: &[String]) -> String {
    let mut parts: Vec<String> = env
        .iter()
        .map(|(k, v)| format!("{k}={}", sh_quote(v)))
        .collect();
    parts.extend(args.iter().map(|a| sh_quote(a)));
    format!(
        "cd {} && {}",
        sh_quote(&dir.to_string_lossy()),
        parts.join(" ")
    )
}

fn powershell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn powershell_command(dir: &Path, env: &BTreeMap<String, String>, args: &[String]) -> String {
    let mut parts = vec![format!(
        "Set-Location -LiteralPath {}",
        powershell_quote(&dir.to_string_lossy())
    )];
    parts.extend(
        env.iter()
            .map(|(k, v)| format!("$env:{k} = {}", powershell_quote(v))),
    );
    let call: Vec<String> = args.iter().map(|a| powershell_quote(a)).collect();
    parts.push(format!("& {}", call.join(" ")));
    parts.join("; ")
}

fn register(name: &str, dir: &Path, def: &DependencyDef, node: &Path) -> Result<Service> {
    let service = planned_service(name);
    let args = program_args(dir, def, node);
    let env = service_env(def, node);
    let log = dir.join(LOG);
    match &service {
        Service::Launchd(plist) => {
            write_private(plist, &launchd_plist(&label(name), &args, &env, dir, &log))?
        }
        Service::Systemd(unit) => write_private(unit, &systemd_unit(name, &args, &env, dir, &log))?,
        Service::Manual(_) => {}
    }
    load(name, &service)?;
    Ok(service)
}

fn load(name: &str, service: &Service) -> Result<()> {
    match service {
        Service::Launchd(plist) => {
            let loaded = crate::core::utils::resolved_command("launchctl")
                .arg("load")
                .arg("-w")
                .arg(plist)
                .stdin(Stdio::null())
                .status()
                .context("run launchctl")?;
            if !loaded.success() {
                anyhow::bail!("launchctl load {} failed ({loaded})", plist.display());
            }
        }
        Service::Systemd(_) => {
            for step in [
                vec!["--user", "daemon-reload"],
                vec!["--user", "enable", "--now", &unit_name(name)],
            ] {
                let status = crate::core::utils::resolved_command("systemctl")
                    .args(&step)
                    .stdin(Stdio::null())
                    .status()
                    .context("run systemctl")?;
                if !status.success() {
                    anyhow::bail!("systemctl {} failed ({status})", step.join(" "));
                }
            }
        }
        Service::Manual(_) => {}
    }
    Ok(())
}

fn write_private(path: &Path, text: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    std::fs::write(path, text).with_context(|| format!("write {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("restrict {}", path.display()))?;
    }
    Ok(())
}

fn xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn launchd_plist(
    label: &str,
    args: &[String],
    env: &[(String, String)],
    dir: &Path,
    log: &Path,
) -> String {
    let args: String = args
        .iter()
        .map(|a| format!("        <string>{}</string>\n", xml(a)))
        .collect();
    let env: String = env
        .iter()
        .map(|(k, v)| {
            format!(
                "        <key>{}</key>\n        <string>{}</string>\n",
                xml(k),
                xml(v)
            )
        })
        .collect();
    let log = xml(&log.to_string_lossy());
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n    <key>Label</key>\n    <string>{label}</string>\n    <key>ProgramArguments</key>\n    <array>\n{args}    </array>\n    <key>EnvironmentVariables</key>\n    <dict>\n{env}    </dict>\n    <key>WorkingDirectory</key>\n    <string>{dir}</string>\n    <key>RunAtLoad</key>\n    <true/>\n    <key>KeepAlive</key>\n    <dict>\n        <key>SuccessfulExit</key>\n        <false/>\n    </dict>\n    <key>ThrottleInterval</key>\n    <integer>30</integer>\n    <key>StandardOutPath</key>\n    <string>{log}</string>\n    <key>StandardErrorPath</key>\n    <string>{log}</string>\n</dict>\n</plist>\n",
        label = xml(label),
        dir = xml(&dir.to_string_lossy()),
    )
}

fn systemd_quote(text: &str) -> String {
    systemd_env_quote(&text.replace('$', "$$"))
}

fn systemd_env_quote(text: &str) -> String {
    let escaped = text
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
        .replace('\n', " ");
    format!("\"{escaped}\"")
}

fn systemd_path(path: &Path) -> String {
    path.to_string_lossy().replace('%', "%%")
}

fn systemd_unit(
    name: &str,
    args: &[String],
    env: &[(String, String)],
    dir: &Path,
    log: &Path,
) -> String {
    let exec: Vec<String> = args.iter().map(|a| systemd_quote(a)).collect();
    let env: String = env
        .iter()
        .map(|(k, v)| format!("Environment={}\n", systemd_env_quote(&format!("{k}={v}"))))
        .collect();
    format!(
        "[Unit]\nDescription=rtk pipeline dependency {name}\n\n[Service]\nExecStart={}\nWorkingDirectory={}\n{env}StandardOutput=append:{}\nStandardError=append:{}\nRestart=on-failure\nRestartSec=30\n\n[Install]\nWantedBy=default.target\n",
        exec.join(" "),
        systemd_path(dir),
        systemd_path(log),
        systemd_path(log),
    )
}

fn launchd_file(name: &str) -> Option<PathBuf> {
    user_dirs::home().map(|home| {
        home.join("Library")
            .join("LaunchAgents")
            .join(format!("{}.plist", label(name)))
    })
}

pub fn registered(name: &str) -> bool {
    launchd_file(name).is_some_and(|p| p.is_file())
        || systemd_user_dir().is_some_and(|d| d.join(unit_name(name)).is_file())
}

fn remove_service(name: &str) -> Option<PathBuf> {
    if let Some(plist) = launchd_file(name)
        && plist.is_file()
    {
        let _ = crate::core::utils::resolved_command("launchctl")
            .arg("unload")
            .arg(&plist)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        // nosemgrep: filesystem-deletion -- the launchd file rtk wrote for this dependency
        let _ = std::fs::remove_file(&plist);
        return Some(plist);
    }
    let unit = systemd_user_dir()?.join(unit_name(name));
    if !unit.is_file() {
        return None;
    }
    let _ = crate::core::utils::resolved_command("systemctl")
        .args(["--user", "disable", "--now", &unit_name(name)])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    // nosemgrep: filesystem-deletion -- the systemd unit rtk wrote for this dependency
    let _ = std::fs::remove_file(&unit);
    let _ = crate::core::utils::resolved_command("systemctl")
        .args(["--user", "daemon-reload"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    Some(unit)
}

pub fn recorded_key_envs() -> Vec<String> {
    let mut keys: Vec<String> = installed_dirs()
        .iter()
        .flat_map(|dir| marker_keys(dir))
        .collect();
    keys.sort();
    keys.dedup();
    keys
}

fn marker_keys(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join(MARKER))
        .ok()
        .and_then(|m| serde_json::from_str::<serde_json::Value>(&m).ok())
        .and_then(|v| {
            v["key_envs"].as_array().map(|keys| {
                keys.iter()
                    .filter_map(|k| k.as_str().map(str::to_string))
                    .collect()
            })
        })
        .unwrap_or_default()
}

fn installed_dirs() -> Vec<PathBuf> {
    let Some(entries) = root().and_then(|r| std::fs::read_dir(r).ok()) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.join(MARKER).is_file())
        .collect();
    dirs.sort();
    dirs
}

pub struct Removed {
    pub lines: Vec<String>,
    pub key_envs: Vec<String>,
}

pub fn remove_services(dry_run: bool) -> Removed {
    let mut out = Removed {
        lines: Vec::new(),
        key_envs: Vec::new(),
    };
    for dir in installed_dirs() {
        let Some(name) = dir.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        out.key_envs.extend(marker_keys(&dir));
        if dry_run {
            out.lines
                .push(format!("{name} service (files kept in {})", dir.display()));
            continue;
        }
        match remove_service(&name) {
            Some(path) => out.lines.push(format!(
                "{name} service: {} (files kept in {})",
                path.display(),
                dir.display()
            )),
            None => out
                .lines
                .push(format!("{name}: files kept in {}", dir.display())),
        }
    }
    out.key_envs.sort();
    out.key_envs.dedup();
    out
}

fn remove_inside_root(dir: &Path) -> Result<()> {
    let root = root().context("no data folder for dependencies")?;
    if dir.parent() != Some(root.as_path()) {
        anyhow::bail!(
            "refusing to remove {}: not an rtk dependency folder",
            dir.display()
        );
    }
    // nosemgrep: filesystem-deletion -- a staging or previous folder inside rtk's dependency root
    std::fs::remove_dir_all(dir).with_context(|| format!("remove {}", dir.display()))
}

pub fn find_node(min_major: u32) -> Option<(PathBuf, String)> {
    node_candidates()
        .into_iter()
        .filter(|path| path.is_file())
        .find_map(|path| {
            let version = node_version(&path)?;
            (major(&version) >= min_major).then_some((path, version))
        })
}

fn node_candidates() -> Vec<PathBuf> {
    let exe = if cfg!(windows) { "node.exe" } else { "node" };
    let mut out: Vec<PathBuf> = which::which_all(exe)
        .map(|found| found.collect())
        .unwrap_or_default();
    let mut dirs: Vec<PathBuf> = Vec::new();
    if cfg!(windows) {
        dirs.push(PathBuf::from(r"C:\Program Files\nodejs"));
    } else {
        dirs.extend(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"].map(PathBuf::from));
        if let Some(home) = user_dirs::home() {
            dirs.push(home.join(".volta").join("bin"));
            dirs.extend(nvm_bins(&home.join(".nvm").join("versions").join("node")));
        }
    }
    for candidate in dirs.into_iter().map(|d| d.join(exe)) {
        if !out.contains(&candidate) {
            out.push(candidate);
        }
    }
    out
}

fn nvm_bins(root: &Path) -> Vec<PathBuf> {
    let Ok(read) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut versions: Vec<(Vec<u32>, PathBuf)> = read
        .filter_map(|e| e.ok())
        .map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            (version_key(&name), e.path().join("bin"))
        })
        .collect();
    versions.sort();
    versions.reverse();
    versions.into_iter().map(|(_, bin)| bin).collect()
}

fn version_key(version: &str) -> Vec<u32> {
    version
        .trim()
        .trim_start_matches('v')
        .split('.')
        .map(|part| part.parse().unwrap_or(0))
        .collect()
}

fn major(version: &str) -> u32 {
    version_key(version).first().copied().unwrap_or(0)
}

fn node_version(node: &Path) -> Option<String> {
    let mut command = command_for(node).ok()?;
    command.arg("--version");
    crate::core::utils::first_line_within(command, NODE_PROBE).map(|line| line.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recipe(body: &str) -> (DependencyDef, BTreeMap<String, UpstreamDef>) {
        let parsed = rtk_engine::pipeline::parse(body, "test.toml");
        let file = parsed.file.expect("test pipeline parses");
        let dep = file
            .dependencies
            .values()
            .next()
            .cloned()
            .unwrap_or_default();
        (dep, file.upstreams)
    }

    #[test]
    fn the_key_variable_comes_from_the_upstream_on_the_listen_address() {
        let (mut dep, upstreams) = recipe(
            "[pipeline]\nname = \"t\"\n\n[upstream.judge]\nprovider = \"laya\"\nmodel = \"laya\"\nbase_url = \"http://localhost:41733/v1/systemone\"\napi_key_env = \"RTK_LAYA_TOKEN\"\n\n[upstream.other]\nprovider = \"anthropic\"\nmodel = \"m\"\napi_key_env = \"ANTHROPIC_API_KEY\"\n",
        );
        dep.listen = Some("127.0.0.1:41733".to_string());
        assert_eq!(key_envs(&dep, &upstreams), ["RTK_LAYA_TOKEN"]);
        dep.listen = Some("127.0.0.1:41734".to_string());
        assert!(key_envs(&dep, &upstreams).is_empty());
    }

    #[test]
    fn service_files_quote_what_the_recipe_controls() {
        let args = vec!["/n o/node".to_string(), "a\"b%c$d".to_string()];
        let env = vec![("K".to_string(), "<v&$x%y>".to_string())];
        let plist = launchd_plist("app.x", &args, &env, Path::new("/d"), Path::new("/d/log"));
        assert!(plist.contains("<string>a&quot;b%c$d</string>"), "{plist}");
        assert!(
            plist.contains("<string>&lt;v&amp;$x%y&gt;</string>"),
            "{plist}"
        );
        assert!(plist.contains("<key>SuccessfulExit</key>"), "{plist}");
        let unit = systemd_unit("x", &args, &env, Path::new("/d"), Path::new("/d/log"));
        assert!(
            unit.contains("ExecStart=\"/n o/node\" \"a\\\"b%%c$$d\""),
            "{unit}"
        );
        assert!(unit.contains("Environment=\"K=<v&$x%%y>\""), "{unit}");
        let unit = systemd_unit(
            "x",
            &args,
            &env,
            Path::new("/h o/5%/d"),
            Path::new("/h o/5%/d/log"),
        );
        assert!(unit.contains("\nWorkingDirectory=/h o/5%%/d\n"), "{unit}");
        assert!(
            unit.contains("\nStandardOutput=append:/h o/5%%/d/log\n"),
            "{unit}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_manual_command_runs_as_printed_from_a_folder_with_spaces_and_quotes() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let dir = tmp.path().join("it's my $HOME dir");
        std::fs::create_dir_all(&dir).expect("install dir");
        let env = BTreeMap::from([("LAYA_MSG".to_string(), "a b'c $HOME".to_string())]);
        let args = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "printf '%s|%s' \"$PWD\" \"$LAYA_MSG\"".to_string(),
        ];
        let line = sh_command(&dir, &env, &args);
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&line)
            .env_clear()
            .output()
            .expect("run sh");
        assert!(out.status.success(), "{line}");
        let pwd = std::fs::canonicalize(&dir).expect("canonical dir");
        let printed = String::from_utf8_lossy(&out.stdout);
        let (printed_dir, msg) = printed.split_once('|').expect("two fields");
        assert_eq!(
            std::fs::canonicalize(printed_dir).expect("printed dir"),
            pwd,
            "{line}"
        );
        assert_eq!(msg, "a b'c $HOME", "{line}");
    }

    #[test]
    fn the_manual_command_keeps_plain_paths_readable() {
        let args = vec![
            "/usr/bin/node".to_string(),
            "/home/u/rtk/laya/server.mjs".to_string(),
        ];
        assert_eq!(
            sh_command(Path::new("/home/u/rtk/laya"), &BTreeMap::new(), &args),
            "cd /home/u/rtk/laya && /usr/bin/node /home/u/rtk/laya/server.mjs"
        );
        assert_eq!(sh_quote("a=b"), "'a=b'");
        assert_eq!(sh_quote(""), "''");
    }

    #[test]
    fn the_windows_manual_command_is_powershell() {
        let env = BTreeMap::from([("K".to_string(), "it's $x".to_string())]);
        let args = vec![
            r"C:\Program Files\nodejs\node.exe".to_string(),
            r"C:\Users\Jo Ann\AppData\Local\rtk\laya\server.mjs".to_string(),
        ];
        assert_eq!(
            powershell_command(
                Path::new(r"C:\Users\Jo Ann\AppData\Local\rtk\laya"),
                &env,
                &args
            ),
            r"Set-Location -LiteralPath 'C:\Users\Jo Ann\AppData\Local\rtk\laya'; $env:K = 'it''s $x'; & 'C:\Program Files\nodejs\node.exe' 'C:\Users\Jo Ann\AppData\Local\rtk\laya\server.mjs'"
        );
    }

    #[test]
    fn the_service_runs_the_shipped_file_from_the_install_folder() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("server.mjs"), "").expect("write");
        let def = DependencyDef {
            run: vec!["node".into(), "server.mjs".into(), "--flag".into()],
            ..DependencyDef::default()
        };
        let args = program_args(dir.path(), &def, Path::new("/opt/node/bin/node"));
        assert_eq!(args[0], "/opt/node/bin/node");
        assert_eq!(PathBuf::from(&args[1]), dir.path().join("server.mjs"));
        assert_eq!(args[2], "--flag");
    }

    #[test]
    fn only_a_folder_inside_the_dependency_root_is_removed() {
        let outside = tempfile::tempdir().expect("tempdir");
        assert!(remove_inside_root(outside.path()).is_err());
        assert!(outside.path().exists());
    }

    #[test]
    fn an_npmrc_reference_is_read_with_or_without_its_default_marker() {
        assert_eq!(
            referenced_names(
                "//r.example/:_authToken=${Company_Token}\nregistry=${REG?}\nx=${}\nbroken=${OPEN"
            ),
            vec!["COMPANY_TOKEN".to_string(), "REG".to_string()]
        );
    }

    #[test]
    fn agent_keys_are_named_apart_from_npm_and_build_settings() {
        for name in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "OPENAI_API_KEY",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "GEMINI_API_KEY",
            "GITHUB_TOKEN",
            "GH_TOKEN",
            "AWS_BEARER_TOKEN_BEDROCK",
            "SOME_VENDOR_API_KEY",
        ] {
            assert!(agent_secret(name), "{name}");
        }
        for setting in [
            "NPM_CONFIG_REGISTRY",
            "NPM_TOKEN",
            "NODE_EXTRA_CA_CERTS",
            "HTTPS_PROXY",
            "CC",
            "SASS_BINARY_SITE",
            "PATH",
        ] {
            assert!(!agent_secret(setting), "{setting}");
        }
    }

    #[test]
    fn the_service_gets_no_variable_the_recipe_or_list_does_not_name() {
        let def = DependencyDef {
            env: BTreeMap::from([("LAYA_PORT".to_string(), "41733".to_string())]),
            ..DependencyDef::default()
        };
        let env = service_env(&def, Path::new("/opt/node/bin/node"));
        let passed: Vec<&str> = passed_env().iter().map(|(n, _)| *n).collect();
        let names: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert!(names.contains(&"LAYA_PORT"));
        assert!(names.contains(&"PATH"));
        assert!(
            names
                .iter()
                .all(|n| *n == "PATH" || *n == "LAYA_PORT" || passed.contains(n))
        );
    }
}
