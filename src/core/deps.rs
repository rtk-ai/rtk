//! Local services a pipeline declares under `[dependency.<name>]`, such as a
//! decision model its classifier asks. rtk installs one only after the user
//! says yes in a terminal, or, with no terminal, when the user named a pipeline
//! from the reviewed catalog with `rtk init -g --pipeline <name>`; no flag or
//! variable answers for any other source. The recipe comes from the pipeline
//! file: an exact package version or file whose hash rtk checks before
//! anything runs. An npm recipe carries a lockfile that pins every package and
//! is installed with `npm ci --ignore-scripts`; an install script runs only for
//! a package the recipe names, after a yes in a terminal. pip installs wheels
//! only. A pipeline from the reviewed catalog says so; any other source is
//! installed at the user's own risk.
//!
//! What was accepted is stored with the install, and only that copy is ever
//! started: when a call to an upstream linked with `dependency = "<name>"`
//! fails, [`wake`] starts it in the background for the calls that follow and
//! leaves one message for the user. A hosted service (Jev, hosted Laya, any
//! API) is never installed, started or stopped. Installs stay until the full
//! `rtk init -g --uninstall`, which stops them and removes them.

use crate::core::user_dirs;
use anyhow::{Context, Result};
use rtk_engine::pipeline::{DependencyDef, Installer, Resolved, UpstreamDef};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MARKER: &str = ".rtk-dependency.json";
const PID: &str = ".pid";
const STAMP: &str = ".start-attempt";
const START_LOCK: &str = ".start.lock";
const CLAIMED: &str = "claimed";
const READY: &str = "ready";
const FAILED: &str = "failed";
const LOG: &str = "service.log";
const RETRY_AFTER_START: Duration = Duration::from_secs(60);
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(1800);
const MAX_DOWNLOAD: u64 = 4 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Health {
    Ready,
    Starting(Option<String>),
    Foreign,
    Down,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Started {
    AlreadyRunning,
    Launched,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Missing,
    Outdated,
    Installed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Review {
    Reviewed(String),
    Unreviewed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Ask,
    Auto,
    NoTerminal,
}

struct Installed {
    fingerprint: String,
    def: DependencyDef,
    dir: PathBuf,
}

pub fn root() -> Option<PathBuf> {
    user_dirs::data().map(|d| d.join("dependencies"))
}

fn dir(name: &str) -> Option<PathBuf> {
    let safe = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if !safe {
        return None;
    }
    root().map(|r| r.join(name))
}

pub fn fingerprint(def: &DependencyDef) -> String {
    hex(&Sha256::digest(recipe_json(def).to_string().as_bytes()))
}

fn recipe_json(def: &DependencyDef) -> serde_json::Value {
    let installer = match &def.installer {
        Some(Installer::Npm {
            package,
            integrity,
            node,
            lock,
            scripts,
        }) => serde_json::json!({
            "npm": package,
            "integrity": integrity,
            "node": node,
            "npm_lock": lock,
            "scripts": scripts,
        }),
        Some(Installer::Pip {
            requirements,
            python,
        }) => serde_json::json!({ "pip": requirements, "python": python }),
        Some(Installer::Binary { platforms }) => {
            let map: serde_json::Map<String, serde_json::Value> = platforms
                .iter()
                .map(|(platform, bin)| {
                    (
                        platform.clone(),
                        serde_json::json!({ "url": bin.url, "sha256": bin.sha256 }),
                    )
                })
                .collect();
            serde_json::json!({ "binary": map })
        }
        None => serde_json::Value::Null,
    };
    serde_json::json!({
        "about": def.about,
        "needs": def.needs,
        "installer": installer,
        "files": def.files,
        "env": def.env,
        "run": def.run,
        "listen": def.listen,
        "health": def.health,
    })
}

fn recipe_from_json(value: &serde_json::Value) -> Option<DependencyDef> {
    let text = |key: &str| value.get(key).and_then(|v| v.as_str()).map(str::to_string);
    let strings = |key: &str| -> BTreeMap<String, String> {
        value
            .get(key)
            .and_then(|v| v.as_object())
            .map(|map| {
                map.iter()
                    .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                    .collect()
            })
            .unwrap_or_default()
    };
    let installer = value.get("installer")?;
    let installer = if let Some(package) = installer.get("npm").and_then(|v| v.as_str()) {
        Installer::Npm {
            package: package.to_string(),
            integrity: installer.get("integrity")?.as_str()?.to_string(),
            node: installer
                .get("node")
                .and_then(|v| v.as_u64())
                .and_then(|n| u32::try_from(n).ok()),
            lock: installer.get("npm_lock")?.as_str()?.to_string(),
            scripts: installer
                .get("scripts")?
                .as_array()?
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
        }
    } else if let Some(items) = installer.get("pip").and_then(|v| v.as_array()) {
        Installer::Pip {
            requirements: items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
            python: installer
                .get("python")
                .and_then(|v| v.as_str())
                .map(str::to_string),
        }
    } else {
        let map = installer.get("binary")?.as_object()?;
        Installer::Binary {
            platforms: map
                .iter()
                .filter_map(|(platform, bin)| {
                    Some((
                        platform.clone(),
                        rtk_engine::pipeline::BinaryDef {
                            url: bin.get("url")?.as_str()?.to_string(),
                            sha256: bin.get("sha256")?.as_str()?.to_string(),
                        },
                    ))
                })
                .collect(),
        }
    };
    Some(DependencyDef {
        about: text("about"),
        needs: text("needs"),
        installer: Some(installer),
        files: strings("files"),
        env: strings("env"),
        run: value
            .get("run")?
            .as_array()?
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        listen: text("listen"),
        health: text("health"),
        unknown: Vec::new(),
        line: None,
    })
}

fn installed(name: &str) -> Option<Installed> {
    let dir = dir(name)?;
    let text = std::fs::read_to_string(dir.join(MARKER)).ok()?;
    let marker: serde_json::Value = serde_json::from_str(&text).ok()?;
    if marker.get("name")?.as_str()? != name {
        return None;
    }
    Some(Installed {
        fingerprint: marker.get("fingerprint")?.as_str()?.to_string(),
        def: recipe_from_json(marker.get("recipe")?)?,
        dir,
    })
}

pub fn state(name: &str, def: &DependencyDef) -> State {
    match installed(name) {
        None => State::Missing,
        Some(found) if found.fingerprint == fingerprint(def) => State::Installed,
        Some(_) => State::Outdated,
    }
}

pub fn platform() -> String {
    let os = std::env::consts::OS;
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        other => other,
    };
    format!("{os}-{arch}")
}

pub fn installable(def: &DependencyDef) -> std::result::Result<(), String> {
    if !def.unknown.is_empty() {
        return Err(format!(
            "its recipe uses keys this rtk does not know: {}",
            def.unknown.join(", ")
        ));
    }
    match &def.installer {
        None => Err("its recipe names no installer this rtk knows".to_string()),
        Some(Installer::Binary { platforms }) if !platforms.contains_key(&platform()) => Err(
            format!("it ships no binary for this computer ({})", platform()),
        ),
        Some(_) => Ok(()),
    }
}

pub fn install(name: &str, def: &DependencyDef) -> Result<()> {
    if let Err(reason) = installable(def) {
        anyhow::bail!("rtk cannot install {name}: {reason}");
    }
    let root = root().context("no data directory for dependencies")?;
    let dir = dir(name).context("no data directory for dependencies")?;
    let previous = root.join(format!(".previous-{name}"));
    if previous.exists() {
        remove_inside_root(&previous)?;
    }
    let replacing = dir.exists();
    if replacing {
        stop(name)?;
        std::fs::rename(&dir, &previous)
            .with_context(|| format!("move the installed {name} aside"))?;
    }
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let Err(error) = install_into(name, &dir, def) else {
        if replacing {
            let _ = remove_inside_root(&previous);
        }
        return Ok(());
    };
    let log = dir.join(LOG);
    let logged = std::fs::metadata(&log).is_ok_and(|m| m.len() > 0);
    if replacing {
        let kept = root.join(format!(".failed-{name}.log"));
        let kept_log = logged && std::fs::rename(&log, &kept).is_ok();
        remove_inside_root(&dir)?;
        std::fs::rename(&previous, &dir)
            .with_context(|| format!("put the previous {name} back"))?;
        let note = if kept_log {
            format!(
                "the previous {name} was put back; the failed install's log is {}",
                kept.display()
            )
        } else {
            format!("the previous {name} was put back")
        };
        return Err(error.context(note));
    }
    if !logged {
        let _ = remove_inside_root(&dir);
    }
    Err(error)
}

pub fn listen_answers(def: &DependencyDef) -> bool {
    def.listen.as_deref().is_some_and(address_answers)
}

pub fn address_answers(address: &str) -> bool {
    socket_addr(address)
        .and_then(|addr| connect(&addr))
        .is_some()
}

fn connect(addr: &SocketAddr) -> Option<TcpStream> {
    // nosemgrep: raw-socket-usage
    TcpStream::connect_timeout(addr, Duration::from_millis(300)).ok()
}

pub(crate) fn command_for(program: &Path) -> Result<Command> {
    let name = program
        .to_str()
        .with_context(|| format!("{} is not a UTF-8 path", program.display()))?;
    Ok(crate::core::utils::resolved_command(name))
}

const INSTALLER_FILES: &[&str] = &[
    "package.json",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "requirements.txt",
];

fn install_into(name: &str, dir: &Path, def: &DependencyDef) -> Result<()> {
    let dir = dir.to_path_buf();
    for (file, text) in &def.files {
        if !rtk_engine::pipeline::valid_file_name(file) {
            anyhow::bail!("{file} is not a plain file name, so rtk does not write it");
        }
        if INSTALLER_FILES
            .iter()
            .any(|own| own.eq_ignore_ascii_case(file))
        {
            anyhow::bail!("{file} belongs to the installer, so a recipe cannot ship it");
        }
        std::fs::write(dir.join(file), text).with_context(|| format!("write {file}"))?;
    }
    match &def.installer {
        Some(Installer::Npm {
            package,
            integrity,
            node,
            lock,
            scripts,
        }) => install_npm(
            name,
            &dir,
            &NpmRecipe {
                package,
                integrity,
                node: *node,
                lock,
                scripts,
            },
        )?,
        Some(Installer::Pip {
            requirements,
            python,
        }) => install_pip(&dir, requirements, python.as_deref())?,
        Some(Installer::Binary { platforms }) => {
            let bin = platforms
                .get(&platform())
                .context("no binary for this computer")?;
            install_binary(&dir, &bin.url, &bin.sha256)?;
        }
        None => anyhow::bail!("no installer"),
    }
    anchored(&dir, def)?;
    let marker = serde_json::json!({
        "name": name,
        "fingerprint": fingerprint(def),
        "recipe": recipe_json(def),
    });
    std::fs::write(dir.join(MARKER), format!("{marker}\n"))
        .with_context(|| format!("record the install of {name}"))?;
    Ok(())
}

fn anchored(dir: &Path, def: &DependencyDef) -> Result<()> {
    if local_paths(dir, def).is_empty() {
        anyhow::bail!(
            "its `run` ({}) names no program or file inside its install folder, so rtk could not tell its process apart from others to stop it",
            def.run.join(" ")
        );
    }
    Ok(())
}

fn install_npm(name: &str, dir: &Path, npm_def: &NpmRecipe) -> Result<()> {
    let NpmRecipe {
        package,
        integrity,
        node: min_node,
        lock,
        scripts,
    } = *npm_def;
    rtk_engine::pipeline::npm_lock_packages(lock, package, integrity)
        .map_err(|reason| anyhow::anyhow!("the recipe's npm lock is not usable: {reason}"))?;
    let (pkg_name, pkg_version) = package
        .rsplit_once('@')
        .with_context(|| format!("{package} names no version"))?;
    let (node, _) = find_node(min_node.unwrap_or(0)).with_context(|| node_missing(min_node))?;
    let bin = node.parent().context("node has no parent directory")?;
    let npm = bin.join(if cfg!(windows) { "npm.cmd" } else { "npm" });
    if !npm.is_file() {
        anyhow::bail!("npm not found next to {}", node.display());
    }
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
        serde_json::from_str(lock).context("read the recipe's npm lock")?;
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
    let path = path_with(&[bin.to_path_buf()])?;
    let npm_run = |args: &[&str], what: &str, clean: bool| -> Result<()> {
        let mut command = command_for(&npm)?;
        if clean {
            command.env_clear().envs(script_env(agent_env()));
        }
        let status = command
            .args(args)
            .args(["--no-audit", "--no-fund", "--loglevel=error"])
            .current_dir(dir)
            .env("PATH", &path)
            .stdin(Stdio::null())
            .stdout(open_log(dir)?)
            .stderr(open_log(dir)?)
            .status()
            .with_context(|| format!("run {}", npm.display()))?;
        if !status.success() {
            anyhow::bail!(
                "{what} failed ({status}); a package may not match its locked hash, see {}",
                dir.join(LOG).display()
            );
        }
        Ok(())
    };
    npm_run(
        &["ci", "--ignore-scripts"],
        &format!("npm ci {package}"),
        false,
    )?;
    for script in scripts {
        npm_run(
            &["rebuild", script.as_str(), "--foreground-scripts"],
            &format!("the install script of {script}"),
            true,
        )?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct NpmRecipe<'a> {
    package: &'a str,
    integrity: &'a str,
    node: Option<u32>,
    lock: &'a str,
    scripts: &'a [String],
}

fn install_pip(dir: &Path, requirements: &[String], min_python: Option<&str>) -> Result<()> {
    let python = find_python(min_python).with_context(|| match min_python {
        Some(v) => format!("Python {v} or newer was not found"),
        None => "Python 3 was not found".to_string(),
    })?;
    let status = command_for(&python)?
        .args(["-I", "-m", "venv", "venv"])
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(open_log(dir)?)
        .stderr(open_log(dir)?)
        .status()
        .with_context(|| format!("run {}", python.display()))?;
    if !status.success() {
        anyhow::bail!(
            "could not create a Python environment; see {}",
            dir.join(LOG).display()
        );
    }
    std::fs::write(
        dir.join("requirements.txt"),
        format!("{}\n", requirements.join("\n")),
    )
    .context("write requirements.txt")?;
    let venv_python = venv_bin(dir).join(if cfg!(windows) {
        "python.exe"
    } else {
        "python"
    });
    let status = command_for(&venv_python)?
        .args([
            "-I",
            "-m",
            "pip",
            "install",
            "--require-hashes",
            "--only-binary=:all:",
            "--no-input",
            "--disable-pip-version-check",
            "-r",
            "requirements.txt",
        ])
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(open_log(dir)?)
        .stderr(open_log(dir)?)
        .status()
        .with_context(|| format!("run {}", venv_python.display()))?;
    if !status.success() {
        anyhow::bail!(
            "pip install failed ({status}); a package may not match its declared hash, see {}",
            dir.join(LOG).display()
        );
    }
    Ok(())
}

fn install_binary(dir: &Path, url: &str, sha256: &str) -> Result<()> {
    let name = url
        .split(['?', '#'])
        .next()
        .and_then(|u| u.rsplit('/').next())
        .filter(|n| {
            !n.is_empty()
                && !n.starts_with('.')
                && n.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        })
        .unwrap_or("download")
        .to_string();
    let file = dir.join(&name);
    let actual = download(url, &file)?;
    if !actual.eq_ignore_ascii_case(sha256) {
        let _ = std::fs::remove_file(&file);
        anyhow::bail!(
            "{url} does not match the hash its pipeline declares (declared {sha256}, downloaded {actual}); nothing was installed"
        );
    }
    let lower = name.to_ascii_lowercase();
    let archive = [".tar.gz", ".tgz", ".tar.xz", ".tar", ".zip"]
        .iter()
        .any(|ext| lower.ends_with(ext));
    if !archive {
        make_executable(&file)?;
        return Ok(());
    }
    let unzip = lower.ends_with(".zip") && cfg!(target_os = "linux");
    let status = if unzip {
        Command::new("unzip")
            .args(["-q", "-o"])
            .arg(&file)
            .arg("-d")
            .arg(dir)
            .status()
    } else {
        Command::new("tar")
            .arg("--no-same-owner")
            .arg("-xf")
            .arg(&file)
            .arg("-C")
            .arg(dir)
            .status()
    }
    .with_context(|| format!("unpack {name}"))?;
    let _ = std::fs::remove_file(&file);
    if !status.success() {
        anyhow::bail!("could not unpack {name}");
    }
    Ok(())
}

fn download(url: &str, file: &Path) -> Result<String> {
    save_response(
        crate::core::http::get_download(url)?,
        url,
        file,
        MAX_DOWNLOAD,
    )
}

pub(crate) fn save_response(
    mut response: ureq::http::Response<ureq::Body>,
    url: &str,
    file: &Path,
    limit: u64,
) -> Result<String> {
    let mut reader = response.body_mut().with_config().limit(limit).reader();
    let mut out =
        std::fs::File::create(file).with_context(|| format!("create {}", file.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .with_context(|| format!("download {url}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n])
            .with_context(|| format!("write {}", file.display()))?;
    }
    Ok(hex(&hasher.finalize()))
}

#[cfg(unix)]
pub(crate) fn make_executable(file: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755))
        .with_context(|| format!("make {} executable", file.display()))
}

#[cfg(not(unix))]
pub(crate) fn make_executable(_file: &Path) -> Result<()> {
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn remove_inside_root(dir: &Path) -> Result<()> {
    let root = root().context("no data directory for dependencies")?;
    if dir.parent() != Some(root.as_path()) {
        anyhow::bail!(
            "refusing to remove {}: not an rtk dependency",
            dir.display()
        );
    }
    std::fs::remove_dir_all(dir).with_context(|| format!("remove {}", dir.display()))
}

fn node_missing(min: Option<u32>) -> String {
    match min {
        Some(major) => format!("Node.js {major} or newer was not found"),
        None => "Node.js was not found".to_string(),
    }
}

pub fn start(name: &str) -> Result<Started> {
    let found = installed(name).with_context(|| format!("{name} is not installed"))?;
    let Some(_held) = start_lock(&found.dir)? else {
        return Ok(Started::AlreadyRunning);
    };
    launch(name, &found)
}

fn lock_file(dir: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(START_LOCK))
}

fn start_lock(dir: &Path) -> Result<Option<std::fs::File>> {
    let file = lock_file(dir).context("open the start lock")?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e).context("take the start lock"),
    }
}

fn held_start_lock(dir: &Path) -> Option<std::fs::File> {
    let file = lock_file(dir).ok()?;
    file.lock().ok()?;
    Some(file)
}

fn launch(name: &str, found: &Installed) -> Result<Started> {
    let listen = found.def.listen.clone().unwrap_or_default();
    match health_of(&found.dir, &found.def) {
        Health::Ready | Health::Starting(_) => return Ok(Started::AlreadyRunning),
        Health::Foreign => {
            anyhow::bail!("another program answers on {listen}, so {name} cannot start there")
        }
        Health::Down => {}
    }
    let (program, path) = resolve_program(found)?;
    let log = open_log(&found.dir)?;
    let mut command = command_for(&program)?;
    command
        .args(launch_args(&found.dir, &found.def))
        .current_dir(&found.dir)
        .env_clear()
        .envs(service_env(agent_env(), &found.def, path))
        .stdin(Stdio::null())
        .stdout(log.try_clone().context("clone the service log")?)
        .stderr(log);
    detach(&mut command);
    let child = command
        .spawn()
        .with_context(|| format!("start {}", program.display()))?;
    if let Err(e) = write_pid(&found.dir, child.id()) {
        terminate(child.id(), true);
        return Err(e);
    }
    Ok(Started::Launched)
}

fn write_pid(dir: &Path, pid: u32) -> Result<()> {
    let staged = dir.join(format!("{PID}.new"));
    std::fs::write(&staged, format!("{pid}\n")).context("record the service process")?;
    std::fs::rename(&staged, dir.join(PID)).context("record the service process")
}

const SERVICE_ENV: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "LANGUAGE",
    "LC_ALL",
    "LC_CTYPE",
    "LC_MESSAGES",
    "TZ",
    "TMPDIR",
    "TEMP",
    "TMP",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "REQUESTS_CA_BUNDLE",
    "SystemRoot",
    "SystemDrive",
    "windir",
    "ComSpec",
    "PATHEXT",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "ProgramData",
    "HOMEDRIVE",
    "HOMEPATH",
    "USERNAME",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
];

const BUILD_ENV: &[&str] = &[
    "CC",
    "CXX",
    "PYTHON",
    "MAKE",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
];

fn listed(list: &[&str], name: &str) -> bool {
    list.iter()
        .any(|allowed| *allowed == name || (cfg!(windows) && allowed.eq_ignore_ascii_case(name)))
}

fn agent_env() -> std::env::VarsOs {
    std::env::vars_os()
}

fn script_env(
    agent: impl Iterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    agent
        .filter(|(name, _)| {
            name.to_str().is_some_and(|name| {
                listed(SERVICE_ENV, name)
                    || listed(BUILD_ENV, name)
                    || name
                        .get(..11)
                        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("npm_config_"))
            })
        })
        .collect()
}

fn service_env(
    agent: impl Iterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
    def: &DependencyDef,
    path: std::ffi::OsString,
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    let kept =
        agent.filter(|(name, _)| name.to_str().is_some_and(|name| listed(SERVICE_ENV, name)));
    let recipe = def
        .env
        .iter()
        .map(|(name, value)| (name.into(), value.into()));
    kept.chain(std::iter::once(("PATH".into(), path)))
        .chain(recipe)
        .collect()
}

fn resolve_program(found: &Installed) -> Result<(PathBuf, std::ffi::OsString)> {
    let mut dirs = vec![
        found.dir.clone(),
        found.dir.join("bin"),
        venv_bin(&found.dir),
        found.dir.join("node_modules").join(".bin"),
    ];
    if let Some(Installer::Npm { node, .. }) = &found.def.installer {
        let (path, _) = find_node(node.unwrap_or(0)).with_context(|| node_missing(*node))?;
        if let Some(bin) = path.parent() {
            dirs.push(bin.to_path_buf());
        }
    }
    let path = path_with(&dirs)?;
    let program = found.def.run.first().context("the recipe has no `run`")?;
    if program.contains('/') || program.contains('\\') {
        let candidate = found.dir.join(program);
        if candidate.is_file() {
            return Ok((candidate, path));
        }
        anyhow::bail!("{program} was not found in {}", found.dir.display());
    }
    let names = program_names(program);
    std::env::split_paths(&path)
        .flat_map(|d| names.iter().map(move |n| d.join(n)))
        .find(|candidate| candidate.is_file())
        .map(|candidate| (candidate, path.clone()))
        .with_context(|| format!("{program} was not found"))
}

fn program_names(program: &str) -> Vec<String> {
    if cfg!(windows) {
        ["", ".exe", ".cmd", ".bat"]
            .iter()
            .map(|ext| format!("{program}{ext}"))
            .collect()
    } else {
        vec![program.to_string()]
    }
}

fn local_arg(dir: &Path, arg: &str) -> Option<PathBuf> {
    let path = Path::new(arg);
    let plain = !arg.is_empty()
        && !arg.starts_with('-')
        && path.is_relative()
        && path
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)));
    let candidate = dir.join(path);
    (plain && candidate.is_file()).then_some(candidate)
}

fn launch_args(dir: &Path, def: &DependencyDef) -> Vec<std::ffi::OsString> {
    def.run
        .iter()
        .skip(1)
        .map(|arg| {
            local_arg(dir, arg)
                .map(PathBuf::into_os_string)
                .unwrap_or_else(|| arg.into())
        })
        .collect()
}

fn local_paths(dir: &Path, def: &DependencyDef) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(program) = def.run.first() {
        let found = if program.contains('/') || program.contains('\\') {
            local_arg(dir, program)
        } else {
            let names = program_names(program);
            [
                dir.to_path_buf(),
                dir.join("bin"),
                venv_bin(dir),
                dir.join("node_modules").join(".bin"),
            ]
            .into_iter()
            .flat_map(|d| names.iter().map(move |n| d.join(n)))
            .find(|candidate| candidate.is_file())
        };
        out.extend(found);
    }
    out.extend(def.run.iter().skip(1).filter_map(|arg| local_arg(dir, arg)));
    out
}

fn venv_bin(dir: &Path) -> PathBuf {
    dir.join("venv")
        .join(if cfg!(windows) { "Scripts" } else { "bin" })
}

fn socket_addr(listen: &str) -> Option<SocketAddr> {
    let (host, port) = listen.rsplit_once(':')?;
    let port: u16 = port.parse().ok()?;
    match host {
        "127.0.0.1" | "localhost" => Some(SocketAddr::from(([127, 0, 0, 1], port))),
        "[::1]" => Some(SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, port))),
        _ => None,
    }
}

fn health_of(dir: &Path, def: &DependencyDef) -> Health {
    let Some(addr) = def.listen.as_deref().and_then(socket_addr) else {
        return Health::Down;
    };
    let Some(stream) = connect(&addr) else {
        return if ours_running(dir, def) {
            Health::Starting(None)
        } else {
            Health::Down
        };
    };
    if !ours_running(dir, def) {
        return Health::Foreign;
    }
    let Some(path) = def.health.as_deref() else {
        return Health::Ready;
    };
    match http_get(stream, path) {
        Some((200..=299, _)) => Health::Ready,
        Some((503, body)) => Health::Starting(short_line(&body)),
        Some(_) => Health::Ready,
        None => Health::Starting(None),
    }
}

fn http_get(mut stream: TcpStream, path: &str) -> Option<(u16, String)> {
    let timeout = Some(Duration::from_millis(800));
    stream.set_read_timeout(timeout).ok()?;
    stream.set_write_timeout(timeout).ok()?;
    write!(
        stream,
        "GET {path} HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut raw = Vec::new();
    stream.take(16 * 1024).read_to_end(&mut raw).ok()?;
    parse_response(&String::from_utf8_lossy(&raw))
}

fn parse_response(raw: &str) -> Option<(u16, String)> {
    let (head, body) = raw.split_once("\r\n\r\n")?;
    let status = head
        .lines()
        .next()?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()?;
    Some((status, body.to_string()))
}

fn short_line(body: &str) -> Option<String> {
    let line = body.trim();
    let plain = !line.is_empty()
        && line.len() <= 120
        && !line.contains('\n')
        && !line.starts_with('{')
        && !line.starts_with('<');
    plain.then(|| crate::core::utils::sanitize_for_terminal(line))
}

fn read_pid(dir: &Path) -> Option<u32> {
    std::fs::read_to_string(dir.join(PID))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
}

fn ours_running(dir: &Path, def: &DependencyDef) -> bool {
    read_pid(dir).is_some_and(|pid| runs(pid, dir, def))
}

fn runs(pid: u32, dir: &Path, def: &DependencyDef) -> bool {
    let anchors = local_paths(dir, def);
    if anchors.is_empty() {
        return false;
    }
    command_line(pid).is_some_and(|line| {
        anchors
            .iter()
            .any(|path| names_path(&line, &path.to_string_lossy()))
    })
}

fn names_path(line: &str, path: &str) -> bool {
    if cfg!(windows) {
        line.to_lowercase().contains(&path.to_lowercase())
    } else {
        line.contains(path)
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn command_line(pid: u32) -> Option<String> {
    let proc = PathBuf::from(format!("/proc/{pid}"));
    let deadline = Instant::now() + Duration::from_millis(100);
    loop {
        let raw = std::fs::read(proc.join("cmdline")).ok()?;
        if !raw.is_empty() {
            let line = String::from_utf8_lossy(&raw)
                .trim_end_matches('\0')
                .replace('\0', " ");
            return (!line.is_empty()).then_some(line);
        }
        let stat = std::fs::read_to_string(proc.join("stat")).ok()?;
        let state = stat
            .rsplit_once(") ")
            .and_then(|(_, rest)| rest.chars().next());
        if state == Some('Z') || Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
pub(crate) fn command_line(pid: u32) -> Option<String> {
    let out = crate::core::utils::resolved_command("ps")
        .args(["-ww", "-o", "command=", "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let line = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !line.is_empty() && !line.contains("<defunct>")).then_some(line)
}

#[cfg(windows)]
pub(crate) fn command_line(pid: u32) -> Option<String> {
    let line = windows_processes(&format!("ProcessId={pid}"))
        .into_iter()
        .find(|(found, _, _)| *found == pid)
        .map(|(_, _, line)| line)?;
    (!line.is_empty()).then_some(line)
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn command_line(_pid: u32) -> Option<String> {
    None
}

#[cfg(target_os = "linux")]
pub(crate) fn processes_running(program: &Path) -> Vec<u32> {
    use std::os::unix::ffi::OsStrExt;
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let wanted = program.as_os_str().as_bytes();
    entries
        .flatten()
        .filter_map(|entry| {
            let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
            let raw = std::fs::read(entry.path().join("cmdline")).ok()?;
            (raw.split(|byte| *byte == 0).next() == Some(wanted)).then_some(pid)
        })
        .collect()
}

#[cfg(all(unix, not(target_os = "linux")))]
pub(crate) fn processes_running(program: &Path) -> Vec<u32> {
    let program = program.to_string_lossy();
    let Ok(out) = crate::core::utils::resolved_command("ps")
        .args(["-A", "-ww", "-o", "pid=,command="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let (pid, command) = line.trim_start().split_once(' ')?;
            let rest = command.trim_start().strip_prefix(program.as_ref())?;
            let whole = rest.is_empty() || rest.starts_with(' ');
            (whole && !command.contains("<defunct>")).then(|| pid.parse().ok())?
        })
        .collect()
}

#[cfg(windows)]
pub(crate) fn processes_running(program: &Path) -> Vec<u32> {
    let Some(name) = program.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    let wanted = program.to_string_lossy().to_lowercase();
    windows_processes(&format!("Name='{name}'"))
        .into_iter()
        .filter(|(_, image, _)| image.to_lowercase() == wanted)
        .map(|(pid, _, _)| pid)
        .collect()
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn processes_running(_program: &Path) -> Vec<u32> {
    Vec::new()
}

#[cfg(windows)]
fn windows_processes(filter: &str) -> Vec<(u32, String, String)> {
    let script = format!(
        "[Console]::OutputEncoding=[Text.Encoding]::UTF8; Get-CimInstance Win32_Process -Filter '{}' | ForEach-Object {{ [string]$_.ProcessId + [char]9 + $_.ExecutablePath + [char]9 + $_.CommandLine }}",
        filter.replace('\'', "''")
    );
    let Ok(out) = crate::core::utils::resolved_command("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(3, '\t');
            let pid = fields.next()?.trim().parse().ok()?;
            let image = fields.next().unwrap_or_default().trim().to_string();
            let command = fields.next().unwrap_or_default().trim().to_string();
            Some((pid, image, command))
        })
        .collect()
}

#[cfg(unix)]
pub(crate) fn terminate(pid: u32, force: bool) -> bool {
    use rustix::process::{Pid, Signal, kill_process, kill_process_group};
    let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return false;
    };
    let signal = if force { Signal::KILL } else { Signal::TERM };
    kill_process_group(pid, signal).is_ok() || kill_process(pid, signal).is_ok()
}

#[cfg(windows)]
pub(crate) fn terminate(pid: u32, _force: bool) -> bool {
    crate::core::utils::resolved_command("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn terminate(_pid: u32, _force: bool) -> bool {
    false
}

#[cfg(unix)]
fn detach(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(windows)]
fn detach(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
}

#[cfg(not(any(unix, windows)))]
fn detach(_command: &mut Command) {}

pub fn stop(name: &str) -> Result<bool> {
    match installed(name) {
        Some(found) => stop_installed(name, &found),
        None => Ok(false),
    }
}

fn stop_installed(name: &str, found: &Installed) -> Result<bool> {
    let Some(pid) = read_pid(&found.dir).filter(|pid| runs(*pid, &found.dir, &found.def)) else {
        let _ = std::fs::remove_file(found.dir.join(PID));
        return Ok(false);
    };
    for (force, wait) in [
        (false, Duration::from_secs(3)),
        (true, Duration::from_secs(1)),
    ] {
        if !terminate(pid, force) && runs(pid, &found.dir, &found.def) {
            anyhow::bail!("could not stop {name} (process {pid})");
        }
        let deadline = Instant::now() + wait;
        while runs(pid, &found.dir, &found.def) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        if !runs(pid, &found.dir, &found.def) {
            let _ = std::fs::remove_file(found.dir.join(PID));
            return Ok(true);
        }
    }
    anyhow::bail!("{name} (process {pid}) is still running after rtk asked it to stop")
}

pub fn wake(upstream: &UpstreamDef) {
    let Some(name) = upstream.dependency.as_deref() else {
        return;
    };
    let Some(found) = installed(name) else {
        return;
    };
    if let Some(message) = wake_installed(name, &found) {
        crate::core::notice::push(message);
    }
}

fn wake_installed(name: &str, found: &Installed) -> Option<String> {
    if recently_claimed(&found.dir) {
        return None;
    }
    match health_of(&found.dir, &found.def) {
        Health::Down => {}
        Health::Ready => {
            mark_ready(&found.dir);
            return None;
        }
        Health::Starting(_) | Health::Foreign => return None,
    }
    let Claim::Launch(_held) = claim_start(&found.dir)? else {
        return Some(format!(
            "rtk started {name}, a local service your pipeline uses, but it stopped soon after. Tool calls run without the rules that need it; its output is in {}, and rtk tries again in {} minutes.",
            found.dir.join(LOG).display(),
            RETRY_AFTER_FAILURE.as_secs() / 60
        ));
    };
    match launch(name, found) {
        Ok(Started::Launched) => Some(format!(
            "rtk started {name}, a local service your pipeline uses. Until it is ready, tool calls run without the rules that need it."
        )),
        Ok(Started::AlreadyRunning) => None,
        Err(e) => {
            let _ = std::fs::write(found.dir.join(STAMP), format!("{FAILED}\n"));
            Some(format!(
                "rtk could not start {name}, a local service your pipeline uses ({e:#}). Tool calls run without the rules that need it; `rtk pipeline status` shows more."
            ))
        }
    }
}

fn recently_claimed(dir: &Path) -> bool {
    let wait = if last_start_failed(dir) {
        RETRY_AFTER_FAILURE
    } else {
        RETRY_AFTER_START
    };
    stamp_age(dir).is_some_and(|age| age < wait)
}

fn stamp_age(dir: &Path) -> Option<Duration> {
    std::fs::metadata(dir.join(STAMP))
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|at| at.elapsed().ok())
}

enum Claim {
    Launch(std::fs::File),
    StoppedSoonAfterStart,
}

fn claim_start(dir: &Path) -> Option<Claim> {
    let held = start_lock(dir).ok().flatten()?;
    if recently_claimed(dir) {
        return None;
    }
    if stamp_is(dir, CLAIMED) && stamp_age(dir).is_some_and(|age| age < RETRY_AFTER_FAILURE) {
        std::fs::write(dir.join(STAMP), format!("{FAILED}\n")).ok()?;
        return Some(Claim::StoppedSoonAfterStart);
    }
    std::fs::write(dir.join(STAMP), format!("{CLAIMED}\n")).ok()?;
    Some(Claim::Launch(held))
}

fn mark_ready(dir: &Path) {
    if !stamp_is(dir, CLAIMED) {
        return;
    }
    if let Some(_held) = start_lock(dir).ok().flatten() {
        let _ = std::fs::write(dir.join(STAMP), format!("{READY}\n"));
    }
}

fn last_start_failed(dir: &Path) -> bool {
    stamp_is(dir, FAILED)
}

fn stamp_is(dir: &Path, kind: &str) -> bool {
    std::fs::read_to_string(dir.join(STAMP)).is_ok_and(|s| s.trim() == kind)
}

pub fn status_lines(resolved: &Resolved) -> Vec<String> {
    let mut out = Vec::new();
    for (name, (def, origin)) in &resolved.dependencies {
        let pipeline = pipeline_name(origin);
        let listen = def.listen.clone().unwrap_or_default();
        let state = if let Err(reason) = installable(def) {
            format!("rtk cannot install it on this computer: {reason}")
        } else {
            match state(name, def) {
                State::Missing => {
                    let busy = address_answers(&listen);
                    if busy {
                        format!(
                            "not installed; another program answers on {listen}. To install it, run `rtk init -g` in a terminal"
                        )
                    } else {
                        "not installed; to install it, run `rtk init -g` in a terminal".to_string()
                    }
                }
                State::Outdated => format!(
                    "the installed copy differs from the one {pipeline} declares; to update it, run `rtk init -g` in a terminal"
                ),
                State::Installed => {
                    let dir = dir(name).unwrap_or_default();
                    match health_of(&dir, def) {
                        Health::Ready => format!("running on {listen}"),
                        Health::Starting(detail) => format!(
                            "starting{}; until it is ready, tool calls run without the rules that need it",
                            detail.map(|d| format!(" ({d})")).unwrap_or_default()
                        ),
                        Health::Foreign => format!(
                            "another program answers on {listen}, so rtk does not start {name} there"
                        ),
                        Health::Down if last_start_failed(&dir) => format!(
                            "not running; the last start failed, see {}",
                            dir.join(LOG).display()
                        ),
                        Health::Down => {
                            "not running; rtk starts it on the next tool call that uses it"
                                .to_string()
                        }
                    }
                }
            }
        };
        out.push(format!("dependency {name} (from {pipeline}): {state}"));
    }
    for name in installed_names() {
        if !resolved.dependencies.contains_key(&name) {
            out.push(format!(
                "dependency {name}: installed, not used by the active pipelines; `rtk init -g --uninstall` removes it"
            ));
        }
    }
    out
}

fn installed_names() -> Vec<String> {
    let mut names = directory_names();
    names.retain(|name| installed(name).is_some());
    names
}

fn directory_names() -> Vec<String> {
    let Some(root) = root() else {
        return Vec::new();
    };
    let Ok(read) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut names: Vec<String> = read
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .filter(|name| dir(name).is_some())
        .collect();
    names.sort();
    names
}

pub fn remove_all(dry_run: bool) -> Result<Vec<PathBuf>> {
    let mut removed = Vec::new();
    for name in directory_names() {
        let Some(dir) = dir(&name) else {
            continue;
        };
        if !dry_run {
            let found = installed(&name);
            if let Some(found) = &found {
                let held = held_start_lock(&dir);
                if let Err(e) = stop_installed(&name, found) {
                    eprintln!(
                        "  [warn] {e:#}; its files stay in {} until it stops",
                        dir.display()
                    );
                    continue;
                }
                let _ = std::fs::remove_file(dir.join(MARKER));
                let _ = stop_installed(&name, found);
                drop(held);
            }
            if remove_inside_root(&dir).is_err() {
                std::thread::sleep(Duration::from_millis(300));
                if let Some(found) = &found {
                    let _ = stop_installed(&name, found);
                }
                remove_inside_root(&dir)?;
            }
        }
        removed.push(dir);
    }
    if !dry_run
        && let Some(root) = root()
        && let Ok(read) = std::fs::read_dir(&root)
    {
        for entry in read.filter_map(|e| e.ok()) {
            let leftover = entry.file_name().to_str().is_some_and(|n| {
                n.starts_with(".previous-") || (n.starts_with(".failed-") && n.ends_with(".log"))
            });
            if !leftover {
                continue;
            }
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                let _ = remove_inside_root(&path);
            } else {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    if !dry_run
        && let Some(root) = root()
        && std::fs::read_dir(&root).is_ok_and(|mut entries| entries.next().is_none())
    {
        let _ = std::fs::remove_dir(&root);
    }
    Ok(removed)
}

pub fn pipeline_name(origin: &str) -> String {
    Path::new(origin)
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| origin.to_string())
}

pub fn review_of(origin: &str, entries: &[crate::core::pipeline_catalog::Entry]) -> Review {
    let name = pipeline_name(origin);
    let Some(installed) = crate::core::pipeline_remote::install_origin(&name) else {
        return Review::Unreviewed;
    };
    let (Some(sha), Some(content)) = (installed.sha, installed.content) else {
        return Review::Unreviewed;
    };
    let path = if Path::new(origin).is_file() {
        PathBuf::from(origin)
    } else {
        match crate::core::pipeline_config::user_pipelines_dir() {
            Some(dir) => dir.join(format!("{name}.toml")),
            None => return Review::Unreviewed,
        }
    };
    let unchanged = std::fs::read_to_string(&path)
        .is_ok_and(|text| crate::core::pipeline_remote::content_digest(&text) == content);
    if !unchanged {
        return Review::Unreviewed;
    }
    let reviewed = entries.iter().any(|entry| {
        entry.canonical() == installed.source && entry.sha.as_deref() == Some(sha.as_str())
    });
    if reviewed {
        Review::Reviewed(sha)
    } else {
        Review::Unreviewed
    }
}

pub fn recipe_lines(name: &str, def: &DependencyDef) -> Vec<String> {
    let clean = crate::core::utils::sanitize_for_terminal;
    let mut out = Vec::new();
    match &def.about {
        Some(about) => out.push(format!("{name}: {}", clean(about))),
        None => out.push(name.to_string()),
    }
    match &def.installer {
        Some(Installer::Npm {
            package,
            integrity,
            node,
            lock,
            scripts,
        }) => {
            let locked = rtk_engine::pipeline::npm_lock_packages(lock, package, integrity)
                .unwrap_or_default();
            out.push(format!(
                "  installs: {} npm packages, each pinned by the sha512 in the pipeline file and checked before anything runs:",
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
                .filter(|p| p.install_script && !scripts.contains(&p.name))
                .map(|p| clean(&p.name))
                .collect();
            if !skipped.is_empty() {
                out.push(format!("  install scripts not run: {}", skipped.join(", ")));
            }
            if !scripts.is_empty() {
                let named: Vec<String> = scripts.iter().map(|s| clean(s)).collect();
                out.push(format!(
                    "  runs the install script of: {} (only after your yes in a terminal)",
                    named.join(", ")
                ));
            }
            if let Some(major) = node {
                out.push(format!("  uses: your Node.js {major} or newer"));
            }
        }
        Some(Installer::Pip {
            requirements,
            python,
        }) => {
            let names: Vec<String> = requirements
                .iter()
                .filter_map(|r| r.split_whitespace().next().map(clean))
                .collect();
            out.push(format!(
                "  installs: pip {} (every hash is checked before anything runs)",
                names.join(", ")
            ));
            out.push(format!(
                "  uses: your Python {}",
                python
                    .as_deref()
                    .map(|v| format!("{} or newer", clean(v)))
                    .unwrap_or_else(|| "3".to_string())
            ));
        }
        Some(Installer::Binary { platforms }) => match platforms.get(&platform()) {
            Some(bin) => out.push(format!(
                "  installs: {} (its sha256 is checked before anything runs)",
                clean(&bin.url)
            )),
            None => out.push(format!("  installs: no binary for {}", platform())),
        },
        None => {}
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
        out.push(format!(
            "  env (only while it runs, never while installing): {}",
            vars.join(", ")
        ));
    }
    if let Some(needs) = &def.needs {
        out.push(format!("  needs: {} (as its author says)", clean(needs)));
    }
    if let Some(dir) = dir(name) {
        out.push(format!("  into: {}", dir.display()));
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Offered {
    Ready,
    Installed,
    Declined,
    Failed(String),
    Unavailable(String),
}

pub fn offer(
    pipeline: &str,
    name: &str,
    def: &DependencyDef,
    review: &Review,
    mode: Mode,
    refusal: &str,
) -> Result<Offered> {
    if let Err(reason) = installable(def) {
        return Ok(Offered::Unavailable(format!(
            "rtk cannot install it on this computer ({reason})"
        )));
    }
    let current = state(name, def);
    if current == State::Installed || (current == State::Missing && listen_answers(def)) {
        return Ok(Offered::Ready);
    }
    let runs_scripts =
        matches!(&def.installer, Some(Installer::Npm { scripts, .. }) if !scripts.is_empty());
    let auto = mode == Mode::Auto && matches!(review, Review::Reviewed(_)) && !runs_scripts;
    if mode == Mode::NoTerminal || (mode == Mode::Auto && !auto) {
        let why = if mode == Mode::Auto && runs_scripts {
            "it runs package install scripts, so rtk installs it only after a yes in a terminal"
        } else if mode == Mode::Auto {
            "rtk-ai has not reviewed this pipeline, so rtk installs it only after a yes in a terminal"
        } else {
            "rtk installs it only after a yes in a terminal"
        };
        let what = if current == State::Outdated {
            format!("the installed copy differs from the one {pipeline} declares; {why}")
        } else {
            format!("not installed; {why}")
        };
        return Ok(Offered::Unavailable(what));
    }
    println!();
    let mut lines = recipe_lines(name, def);
    lines.push(String::new());
    let title = match review {
        Review::Reviewed(sha) => {
            lines.push(format!(
                "Reviewed by rtk-ai at commit {}. The software comes from its authors; rtk-ai takes no responsibility for what it does.",
                crate::core::pipeline_remote::short_sha(sha)
            ));
            format!("{pipeline} needs a local service")
        }
        Review::Unreviewed => {
            lines.push(
                "This pipeline is not reviewed by rtk-ai. You install this dependency at your own risk."
                    .to_string(),
            );
            format!("{pipeline} needs a local service (not reviewed by rtk-ai)")
        }
    };
    if auto {
        lines.push(String::new());
        lines.push(
            "Installing it without a question: you named this reviewed pipeline with --pipeline, and no terminal is here to answer. `rtk init -g --uninstall` stops and removes it."
                .to_string(),
        );
    }
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    crate::core::pipeline_cmd::warning_panel(&title, &refs);
    if !auto {
        let accepted = crate::core::ask::confirm(
            &format!("  Install {name}?"),
            "install it and start it in the background",
            refusal,
        )?;
        if !accepted {
            return Ok(Offered::Declined);
        }
    }
    println!("  Installing {name}…");
    if let Err(e) = install(name, def) {
        return Ok(Offered::Failed(format!("the install failed: {e:#}")));
    }
    match start(name) {
        Ok(_) => {
            println!(
                "  {name}: starting in the background; `rtk pipeline status` shows when it is ready. Until then, tool calls run without the rules that need it. If it stops, rtk starts it again when a tool call needs it."
            );
            Ok(Offered::Installed)
        }
        Err(e) => Ok(Offered::Failed(format!(
            "it was installed but did not start: {e:#}"
        ))),
    }
}

pub fn find_node(min_major: u32) -> Option<(PathBuf, String)> {
    node_candidates()
        .into_iter()
        .filter(|path| path.is_file())
        .find_map(|path| {
            let version = tool_version(&path, &["--version"])?;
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
        dirs.extend(
            [
                "/opt/homebrew/bin",
                "/usr/local/bin",
                "/usr/bin",
                "/snap/bin",
            ]
            .map(PathBuf::from),
        );
        if let Some(home) = user_dirs::home() {
            dirs.push(home.join(".volta").join("bin"));
            dirs.push(home.join(".local").join("bin"));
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

fn find_python(min: Option<&str>) -> Option<PathBuf> {
    let wanted = version_key(min.unwrap_or("3"));
    let names: &[&str] = if cfg!(windows) {
        &["python.exe", "python3.exe"]
    } else {
        &["python3", "python"]
    };
    names
        .iter()
        .flat_map(|exe| {
            which::which_all(exe)
                .map(|found| found.collect::<Vec<_>>())
                .unwrap_or_default()
        })
        .find(|path| {
            tool_version(path, &["--version"])
                .map(|v| version_key(v.trim_start_matches("Python ")))
                .is_some_and(|have| have.first() == Some(&3) && have >= wanted)
        })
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

fn tool_version(tool: &Path, args: &[&str]) -> Option<String> {
    let out = command_for(tool)
        .ok()?
        .args(args)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let text = if out.stdout.is_empty() {
        out.stderr
    } else {
        out.stdout
    };
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&text).trim().to_string())
}

fn path_with(dirs: &[PathBuf]) -> Result<std::ffi::OsString> {
    let existing = std::env::var_os("PATH").unwrap_or_default();
    let paths = dirs.iter().cloned().chain(std::env::split_paths(&existing));
    std::env::join_paths(paths).context("build PATH for the service")
}

fn open_log(dir: &Path) -> Result<std::fs::File> {
    let path = dir.join(LOG);
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))
}

#[cfg(test)]
static TEST_ROOT: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) fn test_root_lock() -> std::sync::MutexGuard<'static, ()> {
    TEST_ROOT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root_lock() -> std::sync::MutexGuard<'static, ()> {
        test_root_lock()
    }

    const INTEGRITY: &str = "sha512-C7eBcUUj/S4Mn2ccQoqflZghEi9OPu6RBUbSjcbnuPbQQAWTVFGxDRoLyyP59hm2t4oF8JbE+dP0IaUE58XsJQ==";

    fn lock() -> String {
        serde_json::json!({
            "lockfileVersion": 3,
            "packages": {
                "": { "dependencies": { "@acme/judge": "1.2.0" } },
                "node_modules/@acme/judge": {
                    "version": "1.2.0",
                    "resolved": "https://registry.npmjs.org/@acme/judge/-/judge-1.2.0.tgz",
                    "integrity": INTEGRITY
                },
                "node_modules/native-addon": {
                    "version": "2.0.1",
                    "resolved": "https://registry.npmjs.org/native-addon/-/native-addon-2.0.1.tgz",
                    "integrity": "sha512-BBBB",
                    "hasInstallScript": true
                }
            }
        })
        .to_string()
    }

    fn recipe(name: &str, run: &str) -> DependencyDef {
        recipe_with(name, run, "")
    }

    fn recipe_with(name: &str, run: &str, extra: &str) -> DependencyDef {
        let lock = lock();
        let text = format!(
            "[dependency.{name}]\nabout = \"a judge\"\nnpm = \"@acme/judge@1.2.0\"\nintegrity = \"{INTEGRITY}\"\nnode = 20\nnpm_lock = '{lock}'\n{extra}run = [\"node\", \"{run}\"]\nlisten = \"127.0.0.1:41899\"\nhealth = \"/health\"\nenv = {{ PORT = \"41899\" }}\n[dependency.{name}.files]\n\"server.mjs\" = \"console.log(1)\"\n"
        );
        let parsed = rtk_engine::pipeline::parse(&text, "t.toml");
        assert!(parsed.diagnostics.is_empty(), "{:#?}", parsed.diagnostics);
        let mut def = parsed.file.expect("parses").dependencies[name].clone();
        def.line = None;
        def
    }

    fn record(name: &str, def: &DependencyDef) -> PathBuf {
        let dir = dir(name).expect("dir");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let marker = serde_json::json!({
            "name": name,
            "fingerprint": fingerprint(def),
            "recipe": recipe_json(def),
        });
        std::fs::write(dir.join(MARKER), marker.to_string()).expect("marker");
        dir
    }

    #[test]
    fn the_accepted_recipe_is_what_gets_started() {
        let _guard = root_lock();
        let def = recipe("roundtrip", "server.mjs");
        let stored = recipe_from_json(&recipe_json(&def)).expect("stored recipe");
        assert_eq!(stored, def);
        assert_eq!(fingerprint(&stored), fingerprint(&def));
        assert_ne!(
            fingerprint(&recipe("roundtrip", "other.mjs")),
            fingerprint(&def)
        );
    }

    #[test]
    fn state_follows_the_recorded_install() {
        let _guard = root_lock();
        let def = recipe("state-probe", "server.mjs");
        assert_eq!(state("state-probe", &def), State::Missing);
        let dir = record("state-probe", &def);
        assert_eq!(state("state-probe", &def), State::Installed);
        assert_eq!(
            state("state-probe", &recipe("state-probe", "changed.mjs")),
            State::Outdated
        );
        remove_inside_root(&dir).expect("remove");
        assert_eq!(state("state-probe", &def), State::Missing);
    }

    #[test]
    fn only_a_dependency_directory_is_ever_removed() {
        let _guard = root_lock();
        let root = root().expect("root");
        std::fs::create_dir_all(&root).expect("mkdir");
        assert!(remove_inside_root(&root).is_err());
        assert!(remove_inside_root(root.parent().expect("parent")).is_err());
        assert!(remove_inside_root(&root.join("a").join("b")).is_err());
        assert!(dir("../escape").is_none());
        assert!(dir("UPPER").is_none());
        assert!(dir("").is_none());
    }

    #[test]
    fn a_failed_install_leaves_nothing_and_uninstall_clears_leftovers() {
        let _guard = root_lock();
        let text = "[dependency.bad]\nrun = [\"x\"]\nlisten = \"127.0.0.1:41896\"\n[dependency.bad.binary.macos-arm64]\nurl = \"https://127.0.0.1:1/x\"\nsha256 = \"9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08\"\n[dependency.bad.binary.macos-x64]\nurl = \"https://127.0.0.1:1/x\"\nsha256 = \"9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08\"\n[dependency.bad.binary.linux-x64]\nurl = \"https://127.0.0.1:1/x\"\nsha256 = \"9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08\"\n[dependency.bad.binary.linux-arm64]\nurl = \"https://127.0.0.1:1/x\"\nsha256 = \"9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08\"\n[dependency.bad.binary.windows-x64]\nurl = \"https://127.0.0.1:1/x\"\nsha256 = \"9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08\"\n";
        let def = rtk_engine::pipeline::parse(text, "t.toml")
            .file
            .expect("parses")
            .dependencies["bad"]
            .clone();
        assert!(install("bad", &def).is_err());
        assert!(!dir("bad").expect("dir").exists());

        let leftover = dir("leftover").expect("dir");
        std::fs::create_dir_all(&leftover).expect("mkdir");
        std::fs::write(leftover.join(LOG), "npm failed").expect("log");
        let removed = remove_all(true).expect("dry run");
        assert!(removed.contains(&leftover));
        assert!(leftover.exists());
        remove_all(false).expect("remove");
        assert!(!leftover.exists());
    }

    fn unreachable_binary(name: &str, listen: &str, run: &str) -> DependencyDef {
        let text = format!(
            "[dependency.{name}]\nrun = [{run}]\nlisten = \"{listen}\"\n[dependency.{name}.binary.{}]\nurl = \"https://127.0.0.1:1/x\"\nsha256 = \"9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08\"\n",
            platform()
        );
        let mut def = rtk_engine::pipeline::parse(&text, "t.toml")
            .file
            .expect("parses")
            .dependencies[name]
            .clone();
        def.line = None;
        def
    }

    #[test]
    fn a_failed_reinstall_puts_the_previous_copy_back() {
        let _guard = root_lock();
        let old = recipe("keep-old", "server.mjs");
        let installed_dir = record("keep-old", &old);
        std::fs::write(installed_dir.join("server.mjs"), "old").expect("write");
        let newer = unreachable_binary("keep-old", "127.0.0.1:41897", "\"x\"");
        let error = install("keep-old", &newer).expect_err("the download cannot succeed");
        assert!(format!("{error:#}").contains("was put back"), "{error:#}");
        assert_eq!(state("keep-old", &old), State::Installed);
        assert_eq!(
            std::fs::read_to_string(installed_dir.join("server.mjs")).expect("read"),
            "old"
        );
        let root = root().expect("root");
        assert!(!root.join(".previous-keep-old").exists());
        remove_inside_root(&installed_dir).expect("cleanup");
        let _ = std::fs::remove_file(root.join(".failed-keep-old.log"));
    }

    #[test]
    fn a_service_already_answering_counts_as_ready() {
        let _guard = root_lock();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let mut def = recipe("answered", "server.mjs");
        def.listen = Some(listener.local_addr().expect("addr").to_string());
        let offered = offer(
            "p",
            "answered",
            &def,
            &Review::Unreviewed,
            Mode::NoTerminal,
            "",
        )
        .expect("offer");
        assert_eq!(offered, Offered::Ready);
        assert!(!dir("answered").expect("dir").exists());
    }

    #[cfg(unix)]
    #[test]
    fn stop_leaves_alone_a_process_that_is_not_the_service() {
        let _guard = root_lock();
        let def = recipe("not-ours", "server.mjs");
        let installed_dir = record("not-ours", &def);
        std::fs::write(installed_dir.join(PID), format!("{}\n", std::process::id())).expect("pid");
        assert!(!stop("not-ours").expect("stop"));
        assert!(!installed_dir.join(PID).exists());
        remove_inside_root(&installed_dir).expect("cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn a_service_still_binding_is_starting_and_stop_ends_its_process_group() {
        let _guard = root_lock();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("bind")
            .local_addr()
            .expect("addr")
            .port();
        let def = unreachable_binary(
            "sleeper",
            &format!("127.0.0.1:{port}"),
            "\"sh\", \"sleeper.sh\"",
        );
        let installed_dir = record("sleeper", &def);
        std::fs::write(installed_dir.join("sleeper.sh"), "sleep 30\n:\n").expect("script");
        let mut command = crate::core::utils::resolved_command("sh");
        command.args(launch_args(&installed_dir, &def));
        detach(&mut command);
        let mut child = command.spawn().expect("spawn sh");
        let pid = child.id();
        std::fs::write(installed_dir.join(PID), format!("{pid}\n")).expect("pid");
        assert_eq!(health_of(&installed_dir, &def), Health::Starting(None));
        assert!(stop("sleeper").expect("stop"));
        assert!(!runs(pid, &installed_dir, &def));
        let _ = child.wait();
        remove_inside_root(&installed_dir).expect("cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn a_process_running_a_same_named_script_elsewhere_is_not_ours() {
        let _guard = root_lock();
        let def = unreachable_binary("lookalike", "127.0.0.1:41895", "\"sh\", \"server.sh\"");
        let installed_dir = record("lookalike", &def);
        std::fs::write(installed_dir.join("server.sh"), "sleep 30\n:\n").expect("script");
        let elsewhere = crate::core::test_isolation::tempdir();
        let foreign_script = elsewhere.path().join("server.sh");
        std::fs::write(&foreign_script, "sleep 30\n:\n").expect("script");
        let mut foreign = crate::core::utils::resolved_command("sh")
            .arg(&foreign_script)
            .spawn()
            .expect("spawn foreign");
        let mut ours = crate::core::utils::resolved_command("sh")
            .args(launch_args(&installed_dir, &def))
            .spawn()
            .expect("spawn ours");
        assert!(!runs(foreign.id(), &installed_dir, &def));
        assert!(runs(ours.id(), &installed_dir, &def));
        let _ = foreign.kill();
        let _ = ours.kill();
        let _ = foreign.wait();
        let _ = ours.wait();
        remove_inside_root(&installed_dir).expect("cleanup");
    }

    #[test]
    fn a_recipe_that_runs_nothing_from_its_install_folder_is_refused() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut def = recipe("anchor", "server.mjs");
        def.run = vec!["npx".to_string(), "acme-judge".to_string()];
        let error = anchored(tmp.path(), &def).expect_err("refused");
        assert!(format!("{error:#}").contains("npx acme-judge"), "{error:#}");
        def.run = vec!["node".to_string(), "server.mjs".to_string()];
        assert!(anchored(tmp.path(), &def).is_err());
        std::fs::write(tmp.path().join("server.mjs"), "1").expect("script");
        assert!(anchored(tmp.path(), &def).is_ok());
    }

    #[test]
    fn launch_args_point_inside_the_install_folder() {
        let _guard = root_lock();
        let installed_dir = record("args-probe", &recipe("args-probe", "server.mjs"));
        std::fs::write(installed_dir.join("server.mjs"), "1").expect("script");
        let mut def = recipe("args-probe", "server.mjs");
        def.run = [
            "node",
            "server.mjs",
            "--port",
            "../server.mjs",
            "missing.mjs",
        ]
        .map(String::from)
        .to_vec();
        let args: Vec<String> = launch_args(&installed_dir, &def)
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                installed_dir
                    .join("server.mjs")
                    .to_string_lossy()
                    .into_owned(),
                "--port".to_string(),
                "../server.mjs".to_string(),
                "missing.mjs".to_string(),
            ]
        );
        remove_inside_root(&installed_dir).expect("cleanup");
    }

    #[test]
    fn the_consent_panel_lists_every_locked_package_and_its_scripts() {
        let _guard = root_lock();
        let skipped = recipe_lines("lock-shown", &recipe("lock-shown", "server.mjs"));
        assert!(
            skipped.iter().any(|l| l.contains("2 npm packages")),
            "{skipped:#?}"
        );
        assert!(
            skipped
                .iter()
                .any(|l| l.contains("@acme/judge@1.2.0") && l.contains("native-addon@2.0.1")),
            "{skipped:#?}"
        );
        assert!(
            skipped
                .iter()
                .any(|l| l.contains("install scripts not run: native-addon")),
            "{skipped:#?}"
        );
        let named = recipe_lines(
            "lock-shown",
            &recipe_with("lock-shown", "server.mjs", "scripts = [\"native-addon\"]\n"),
        );
        assert!(
            named
                .iter()
                .any(|l| l.contains("runs the install script of: native-addon")),
            "{named:#?}"
        );
        assert!(!named.iter().any(|l| l.contains("not run")), "{named:#?}");
    }

    #[test]
    fn a_service_gets_no_credential_from_the_agent_environment() {
        let mut def = DependencyDef::default();
        def.env.insert("PORT".to_string(), "41899".to_string());
        def.env
            .insert("HOME".to_string(), "/recipe/home".to_string());
        let agent = [
            ("ANTHROPIC_API_KEY", "sk-agent"),
            ("GITHUB_TOKEN", "ghp-agent"),
            ("HF_TOKEN", "hf-agent"),
            ("PATH", "/agent/bin"),
            ("HTTPS_PROXY", "http://proxy.corp:3128"),
            ("HOME", "/home/me"),
            ("LANG", "fr_FR.UTF-8"),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()));
        let env = service_env(agent, &def, "/svc/bin".into());
        let seen: std::collections::HashMap<String, String> = env
            .into_iter()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
            .collect();
        let reached: Vec<&str> = ["ANTHROPIC_API_KEY", "GITHUB_TOKEN", "HF_TOKEN"]
            .into_iter()
            .filter(|name| seen.contains_key(*name))
            .collect();
        assert!(reached.is_empty(), "{reached:?} reached the service");
        assert_eq!(seen["HTTPS_PROXY"], "http://proxy.corp:3128");
        assert_eq!(seen["LANG"], "fr_FR.UTF-8");
        assert_eq!(seen["PATH"], "/svc/bin");
        assert_eq!(seen["PORT"], "41899");
        assert_eq!(seen["HOME"], "/recipe/home", "the recipe's own value wins");
    }

    #[test]
    fn a_recipe_cannot_ship_a_file_the_installer_reads() {
        let tmp = crate::core::test_isolation::tempdir();
        for name in [
            "npm-shrinkwrap.json",
            "Package-Lock.json",
            "requirements.txt",
        ] {
            let dir = tmp.path().join(name.to_ascii_lowercase());
            std::fs::create_dir_all(&dir).expect("install folder");
            let mut def = DependencyDef::default();
            def.files.insert(name.to_string(), "{}".to_string());
            let err = install_into("dep", &dir, &def).expect_err("refused");
            assert!(
                format!("{err:#}").contains("belongs to the installer"),
                "{name}: {err:#}"
            );
            assert!(!dir.join(name).exists(), "{name} was written");
        }
    }

    #[test]
    fn install_scripts_get_no_credential_from_the_agent_environment() {
        let agent = [
            ("ANTHROPIC_API_KEY", "sk-agent"),
            ("GITHUB_TOKEN", "ghp-agent"),
            ("NPM_TOKEN", "npm-agent"),
            ("PATH", "/agent/bin"),
            ("HOME", "/home/me"),
            ("HTTPS_PROXY", "http://proxy.corp:3128"),
            ("npm_config_registry", "https://npm.corp/"),
            ("NPM_CONFIG_CAFILE", "/etc/corp.pem"),
            ("CXX", "clang++"),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()));
        let mut kept: Vec<String> = script_env(agent)
            .into_iter()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        kept.sort();
        assert_eq!(
            kept,
            [
                "CXX",
                "HOME",
                "HTTPS_PROXY",
                "NPM_CONFIG_CAFILE",
                "npm_config_registry"
            ]
        );
    }

    #[test]
    fn a_file_name_that_leaves_the_install_folder_is_not_written() {
        let tmp = crate::core::test_isolation::tempdir();
        let dir = tmp.path().join("dep");
        std::fs::create_dir_all(&dir).expect("install folder");
        let mut def = DependencyDef::default();
        def.files
            .insert("../escaped.mjs".to_string(), "console.log(1)".to_string());
        let err = install_into("dep", &dir, &def).expect_err("refused");
        assert!(
            format!("{err:#}").contains("not a plain file name"),
            "{err:#}"
        );
        assert!(!tmp.path().join("escaped.mjs").exists());
    }

    #[test]
    fn install_scripts_are_never_run_without_a_terminal_yes() {
        let _guard = root_lock();
        let def = recipe_with(
            "auto-scripts",
            "server.mjs",
            "scripts = [\"native-addon\"]\n",
        );
        let offered = offer(
            "p",
            "auto-scripts",
            &def,
            &Review::Reviewed("0123456789abcdef".to_string()),
            Mode::Auto,
            "",
        )
        .expect("offer");
        assert!(
            matches!(&offered, Offered::Unavailable(reason) if reason.contains("install scripts")),
            "{offered:?}"
        );
        assert!(!dir("auto-scripts").expect("dir").exists());
    }

    #[test]
    fn a_stamp_dated_in_the_future_does_not_block_starts() {
        let _guard = root_lock();
        let stamped = dir("future-stamp").expect("dir");
        std::fs::create_dir_all(&stamped).expect("mkdir");
        let file = std::fs::File::create(stamped.join(STAMP)).expect("stamp");
        file.set_modified(std::time::SystemTime::now() + Duration::from_secs(3600))
            .expect("set mtime");
        drop(file);
        assert!(!recently_claimed(&stamped));
        assert!(claim_start(&stamped).is_some());
        assert!(recently_claimed(&stamped));
        remove_inside_root(&stamped).expect("cleanup");
    }

    #[test]
    fn the_consent_panel_shows_the_service_environment() {
        let _guard = root_lock();
        let def = recipe("env-shown", "server.mjs");
        assert!(
            recipe_lines("env-shown", &def)
                .iter()
                .any(|l| l.contains("PORT=41899") && l.contains("only while it runs"))
        );
    }

    #[test]
    fn without_a_terminal_nothing_is_installed() {
        let _guard = root_lock();
        let def = recipe("no-terminal", "server.mjs");
        let offered = offer(
            "p",
            "no-terminal",
            &def,
            &Review::Unreviewed,
            Mode::NoTerminal,
            "",
        )
        .expect("offer");
        assert!(matches!(offered, Offered::Unavailable(_)), "{offered:?}");
        assert_eq!(state("no-terminal", &def), State::Missing);
        assert!(!dir("no-terminal").expect("dir").exists());
    }

    #[test]
    fn named_without_a_terminal_an_unreviewed_pipeline_installs_nothing() {
        let _guard = root_lock();
        let def = recipe("auto-unreviewed", "server.mjs");
        let offered = offer(
            "p",
            "auto-unreviewed",
            &def,
            &Review::Unreviewed,
            Mode::Auto,
            "",
        )
        .expect("offer");
        assert!(
            matches!(&offered, Offered::Unavailable(reason) if reason.contains("has not reviewed")),
            "{offered:?}"
        );
        assert_eq!(state("auto-unreviewed", &def), State::Missing);
        assert!(!dir("auto-unreviewed").expect("dir").exists());
    }

    #[test]
    fn a_recipe_this_computer_cannot_use_is_reported_not_installed() {
        let _guard = root_lock();
        let text = "[dependency.bin]\nrun = [\"x\"]\nlisten = \"127.0.0.1:41898\"\n[dependency.bin.binary.plan9-mips]\nurl = \"https://example.com/x\"\nsha256 = \"9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08\"\n";
        let def = rtk_engine::pipeline::parse(text, "t.toml")
            .file
            .expect("parses")
            .dependencies["bin"]
            .clone();
        assert!(installable(&def).is_err_and(|r| r.contains("no binary for this computer")));
        assert!(install("bin", &def).is_err());
        let mut newer = recipe("newer", "server.mjs");
        newer.unknown = vec!["cargo".to_string()];
        assert!(installable(&newer).is_err_and(|r| r.contains("cargo")));
    }

    #[test]
    fn only_a_linked_installed_dependency_is_woken() {
        let _guard = root_lock();
        let hosted = UpstreamDef {
            provider: "jev".to_string(),
            base_url: Some("https://api.example.com/v1/systemone".to_string()),
            ..Default::default()
        };
        wake(&hosted);
        let missing = UpstreamDef {
            dependency: Some("never-installed".to_string()),
            base_url: Some("http://127.0.0.1:41897/v1/systemone".to_string()),
            ..Default::default()
        };
        wake(&missing);
        assert!(!dir("never-installed").expect("dir").exists());
    }

    fn age_stamp(dir: &Path, by: Duration) {
        std::fs::File::options()
            .write(true)
            .open(dir.join(STAMP))
            .expect("stamp")
            .set_modified(std::time::SystemTime::now() - by)
            .expect("age");
    }

    #[test]
    fn a_start_is_tried_once_then_waits() {
        let _guard = root_lock();
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(matches!(claim_start(tmp.path()), Some(Claim::Launch(_))));
        assert!(claim_start(tmp.path()).is_none());
        std::fs::write(tmp.path().join(STAMP), FAILED).expect("fail");
        age_stamp(tmp.path(), Duration::from_secs(120));
        assert!(claim_start(tmp.path()).is_none());
        age_stamp(tmp.path(), RETRY_AFTER_FAILURE + Duration::from_secs(60));
        assert!(matches!(claim_start(tmp.path()), Some(Claim::Launch(_))));
    }

    #[test]
    fn a_service_never_seen_ready_waits_like_a_failed_start() {
        let _guard = root_lock();
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(matches!(claim_start(tmp.path()), Some(Claim::Launch(_))));
        age_stamp(tmp.path(), Duration::from_secs(120));
        assert!(matches!(
            claim_start(tmp.path()),
            Some(Claim::StoppedSoonAfterStart)
        ));
        assert!(last_start_failed(tmp.path()));
        assert!(claim_start(tmp.path()).is_none());
    }

    #[test]
    fn a_service_seen_ready_starts_again_when_it_stops() {
        let _guard = root_lock();
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(matches!(claim_start(tmp.path()), Some(Claim::Launch(_))));
        mark_ready(tmp.path());
        assert!(stamp_is(tmp.path(), READY));
        age_stamp(tmp.path(), Duration::from_secs(120));
        assert!(matches!(claim_start(tmp.path()), Some(Claim::Launch(_))));
        std::fs::write(tmp.path().join(STAMP), FAILED).expect("fail");
        mark_ready(tmp.path());
        assert!(last_start_failed(tmp.path()));
    }

    #[test]
    fn a_claim_older_than_the_failure_wait_starts_again() {
        let _guard = root_lock();
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(matches!(claim_start(tmp.path()), Some(Claim::Launch(_))));
        age_stamp(tmp.path(), RETRY_AFTER_FAILURE + Duration::from_secs(60));
        assert!(matches!(claim_start(tmp.path()), Some(Claim::Launch(_))));
    }

    #[cfg(unix)]
    #[test]
    fn a_service_that_exits_right_after_its_start_is_not_started_every_minute() {
        let _guard = root_lock();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("a free port")
            .port();
        let mut def = recipe("exits-at-once", "server.mjs");
        def.installer = Some(Installer::Binary {
            platforms: Default::default(),
        });
        def.run = vec!["./false".to_string()];
        def.listen = Some(format!("127.0.0.1:{port}"));
        def.health = None;
        let dir = record("exits-at-once", &def);
        std::os::unix::fs::symlink("/usr/bin/false", dir.join("false")).expect("stand-in service");
        let found = installed("exits-at-once").expect("installed");

        let first = wake_installed("exits-at-once", &found).expect("a first start");
        assert!(first.contains("Until it is ready"), "{first}");
        let deadline = Instant::now() + Duration::from_secs(10);
        while health_of(&dir, &def) != Health::Down && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        age_stamp(&dir, Duration::from_secs(120));
        let second = wake_installed("exits-at-once", &found).expect("a notice");
        assert!(second.contains("but it stopped soon after"), "{second}");
        assert!(
            second.contains(&dir.join(LOG).display().to_string()),
            "{second}"
        );
        assert!(wake_installed("exits-at-once", &found).is_none());
        age_stamp(&dir, Duration::from_secs(600));
        assert!(wake_installed("exits-at-once", &found).is_none());
        remove_inside_root(&dir).expect("cleanup");
    }

    #[test]
    fn only_one_caller_holds_the_start_at_a_time() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let held = claim_start(tmp.path()).expect("first claim");
        let stamp = std::fs::File::options()
            .write(true)
            .open(tmp.path().join(STAMP))
            .expect("stamp");
        stamp
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(3600))
            .expect("age");
        assert!(claim_start(tmp.path()).is_none());
        assert!(start_lock(tmp.path()).expect("lock").is_none());
        drop(held);
        assert!(start_lock(tmp.path()).expect("lock").is_some());
        assert!(claim_start(tmp.path()).is_some());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_command_line_is_read_from_proc() {
        let exe = std::env::current_exe().expect("the test executable");
        let name = exe.file_name().and_then(|n| n.to_str()).expect("a name");
        let line = command_line(std::process::id()).expect("this process");
        assert!(line.contains(name), "{line}");
        assert_eq!(command_line(u32::MAX), None);
    }

    #[test]
    fn the_process_id_is_replaced_whole() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_pid(tmp.path(), 41).expect("first pid");
        write_pid(tmp.path(), 42).expect("second pid");
        assert_eq!(read_pid(tmp.path()), Some(42));
        assert!(!tmp.path().join(format!("{PID}.new")).exists());
    }

    #[test]
    fn health_answers_and_addresses_parse() {
        let _guard = root_lock();
        assert_eq!(
            parse_response("HTTP/1.1 503 Service Unavailable\r\n\r\ndownloading model.onnx 42%"),
            Some((503, "downloading model.onnx 42%".to_string()))
        );
        assert_eq!(parse_response("garbage"), None);
        assert_eq!(
            short_line("downloading model.onnx 42%").as_deref(),
            Some("downloading model.onnx 42%")
        );
        assert_eq!(short_line("{\"error\":\"loading\"}"), None);
        assert_eq!(short_line(""), None);
        assert_eq!(
            socket_addr("127.0.0.1:41733"),
            Some(SocketAddr::from(([127, 0, 0, 1], 41733)))
        );
        assert!(socket_addr("[::1]:9000").is_some());
        assert_eq!(socket_addr("10.0.0.1:41733"), None);
    }

    #[test]
    fn a_catalog_pin_is_reviewed_any_other_is_not() {
        let _guard = root_lock();
        let sha = "26b8683d0eeffde220a8d25a60b9654f752c7eb4";
        let reviewed = "schema_version = 1\n[pipeline]\nname = \"review-probe\"\n";
        let dir = crate::core::pipeline_config::user_pipelines_dir().expect("pipelines dir");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let file = dir.join("review-probe.toml");
        std::fs::write(&file, reviewed).expect("write");
        let origin = file.display().to_string();
        crate::core::pipeline_remote::record_install(
            "review-probe",
            "github:acme/rtk-pipeline-probe",
            Some(sha),
            reviewed,
        );
        let entry = |sha: &str| crate::core::pipeline_catalog::Entry {
            id: "acme/rtk-pipeline-probe".to_string(),
            name: "review-probe".to_string(),
            result: None,
            requires: Vec::new(),
            sha: Some(sha.to_string()),
            install: format!("rtk pipeline add github:acme/rtk-pipeline-probe@{sha}"),
            note: None,
        };
        assert_eq!(
            review_of(&origin, &[entry(sha)]),
            Review::Reviewed(sha.to_string())
        );
        assert_eq!(
            review_of("review-probe", &[entry(sha)]),
            Review::Reviewed(sha.to_string())
        );
        assert_eq!(
            review_of(
                &origin,
                &[entry("0000000000000000000000000000000000000000")]
            ),
            Review::Unreviewed
        );
        assert_eq!(
            review_of("/x/never-added.toml", &[entry(sha)]),
            Review::Unreviewed
        );
        std::fs::write(&file, format!("{reviewed}# edited\n")).expect("edit");
        assert_eq!(review_of(&origin, &[entry(sha)]), Review::Unreviewed);
        std::fs::write(&file, reviewed).expect("restore");
        crate::core::pipeline_remote::forget_install("review-probe");
        assert_eq!(review_of(&origin, &[entry(sha)]), Review::Unreviewed);
    }
}
