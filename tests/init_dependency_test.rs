//! A pipeline's local service is installed only by `rtk init` after a yes in a
//! terminal, and `rtk init -g --uninstall` removes its service but keeps its files.
#![cfg(all(unix, feature = "engine"))]

use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod common;

const MS_INTEGRITY: &str = "sha512-6FlzubTLZG3J2a/NVCAleEhjzq5oxgHyaCU9yYXvcLsvoVaHJq/s5xXI6/XXP6tz7R9xAOtHnSO/tXtF3WRTlA==";

fn data_dir(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support/rtk")
    } else {
        home.join(".local/share/rtk")
    }
}

fn service_file(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library/LaunchAgents/app.rtk-ai.dependency.svc.plist")
    } else {
        home.join(".config/systemd/user/rtk-dependency-svc.service")
    }
}

fn stub(bin: &Path, name: &str, body: &str) {
    let path = bin.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write stub");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod stub");
    if name == "node" {
        let mut tries = 0;
        let probe = loop {
            match Command::new(&path).arg("--version").output() {
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && tries < 20 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(50));
                }
                other => break other.expect("run the node stub once"),
            }
        };
        assert!(probe.status.success(), "the node stub does not run");
    }
}

fn rtk(home: &Path, bin: &Path, args: &[&str]) -> Command {
    let mut cmd = common::rtk_command();
    let mut paths = vec![bin.to_path_buf()];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    cmd.args(args)
        .current_dir(home)
        .env("PATH", std::env::join_paths(paths).expect("test PATH"))
        .env("HOME", home)
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("RTK_DB_PATH", home.join("rtk.db"))
        .env("RTK_PROXY_BIND", "127.0.0.1:59998")
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("https_proxy", "http://127.0.0.1:1")
        .stdin(Stdio::null());
    cmd
}

fn service_tools(bin: &Path, log: &Path) {
    let record = format!("echo \"$0 $*\" >> '{}'", log.display());
    stub(bin, "launchctl", &record);
    stub(bin, "systemctl", &record);
}

#[test]
fn uninstall_removes_the_service_and_rtks_key_value_but_keeps_the_files() {
    let home = common::tempdir();
    let bin = home.path().join("bin");
    std::fs::create_dir_all(&bin).expect("bin");
    let log = home.path().join("service-tools.log");
    service_tools(&bin, &log);
    let dir = data_dir(home.path()).join("dependencies/svc");
    std::fs::create_dir_all(&dir).expect("dependency dir");
    std::fs::write(
        dir.join(".rtk-dependency.json"),
        r#"{"name":"svc","fingerprint":"x","key_envs":["SVC_TOKEN","USER_TOKEN"]}"#,
    )
    .expect("marker");
    std::fs::write(dir.join("server.mjs"), "").expect("file");
    let service = service_file(home.path());
    std::fs::create_dir_all(service.parent().expect("parent")).expect("service dir");
    std::fs::write(&service, "").expect("service file");
    let settings = home.path().join(".claude/settings.json");
    std::fs::create_dir_all(settings.parent().expect("parent")).expect("claude dir");
    std::fs::write(
        &settings,
        r#"{"env":{"SVC_TOKEN":"local","USER_TOKEN":"theirs"}}"#,
    )
    .expect("settings");

    let out = rtk(home.path(), &bin, &["init", "-g", "--uninstall"])
        .output()
        .expect("run rtk");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(!service.exists(), "the service file stays: {stdout}");
    assert!(dir.join("server.mjs").exists(), "the files were removed");
    assert!(stdout.contains("files kept in"), "{stdout}");
    let calls = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(
        calls.contains("unload") || calls.contains("disable --now rtk-dependency-svc.service"),
        "{calls}"
    );
    let root: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&settings).expect("settings"))
            .expect("settings json");
    assert_eq!(root["env"], serde_json::json!({ "USER_TOKEN": "theirs" }));
}

#[test]
fn without_a_terminal_init_installs_no_service() {
    let home = common::tempdir();
    let bin = home.path().join("bin");
    std::fs::create_dir_all(&bin).expect("bin");
    let log = home.path().join("service-tools.log");
    service_tools(&bin, &log);
    let pipeline = home.path().join("pipeline.toml");
    std::fs::write(
        &pipeline,
        format!(
            "[pipeline]\nname = \"deptest\"\n\n[dependency.svc]\nnpm = \"ms@2.1.3\"\nintegrity = \"{MS_INTEGRITY}\"\nnpm_lock = '{}'\nrun = [\"node\", \"server.mjs\"]\nlisten = \"127.0.0.1:41998\"\n",
            serde_json::json!({
                "lockfileVersion": 3,
                "packages": {
                    "": { "dependencies": { "ms": "2.1.3" } },
                    "node_modules/ms": {
                        "version": "2.1.3",
                        "resolved": "https://registry.npmjs.org/ms/-/ms-2.1.3.tgz",
                        "integrity": MS_INTEGRITY,
                    },
                },
            })
        ),
    )
    .expect("pipeline");
    stub(
        &bin,
        "gh",
        &format!(
            "case \"$*\" in *contents/pipeline.toml*) cat '{}';; *) exit 1;; esac",
            pipeline.display()
        ),
    );
    let sha = "a".repeat(40);
    let data = data_dir(home.path());
    std::fs::create_dir_all(&data).expect("data dir");
    std::fs::write(
        data.join("pipeline-catalog.json"),
        serde_json::json!({
            "generated": "2099-01-01T00:00:00.000Z",
            "pipelines": [{
                "id": "tester/rtk-pipeline-deptest",
                "name": "deptest",
                "sha": sha,
                "install": format!("rtk pipeline add github:tester/rtk-pipeline-deptest@{sha}"),
            }],
        })
        .to_string(),
    )
    .expect("catalog");

    let out = rtk(
        home.path(),
        &bin,
        &["init", "-g", "--agent", "claude", "--pipeline", "deptest"],
    )
    .env("RTK_TELEMETRY_DISABLED", "1")
    .output()
    .expect("run rtk");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("installs only after a yes"),
        "{stdout}\n{stderr}"
    );
    assert!(!data.join("dependencies").exists(), "{stdout}");
    assert!(!service_file(home.path()).exists());
    assert!(!log.exists(), "a service tool ran");
}

struct Terminal {
    keys: File,
    screen: Arc<Mutex<Vec<u8>>>,
    child: Child,
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Terminal {
    fn start(mut cmd: Command) -> Self {
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).expect("open a pty");
        grantpt(&master).expect("grant the pty");
        unlockpt(&master).expect("unlock the pty");
        let name = ptsname(&master, Vec::new()).expect("name the pty");
        let tty = OpenOptions::new()
            .read(true)
            .write(true)
            .open(OsStr::from_bytes(name.as_bytes()))
            .expect("open the terminal side");
        cmd.stdin(Stdio::from(tty.try_clone().expect("clone tty")))
            .stdout(Stdio::from(tty.try_clone().expect("clone tty")))
            .stderr(Stdio::from(tty));
        let child = cmd.spawn().expect("start rtk");
        drop(cmd);
        let keys = File::from(master);
        let mut reader = keys.try_clone().expect("clone the pty");
        let screen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&screen);
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                sink.lock().expect("screen").extend_from_slice(&buf[..n]);
            }
        });
        Terminal {
            keys,
            screen,
            child,
        }
    }

    fn text(&self) -> String {
        let raw = String::from_utf8_lossy(&self.screen.lock().expect("screen")).into_owned();
        regex::Regex::new(r"\x1b\[[0-9;?]*[A-Za-z]|\x1b\][^\x07]*\x07")
            .expect("regex")
            .replace_all(&raw, "")
            .replace("\r\n", "\n")
    }

    fn wait_for_any(&self, needles: &[&str], secs: u64) -> String {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            let text = self.text();
            if needles.iter().any(|n| text.contains(n)) {
                std::thread::sleep(Duration::from_millis(300));
                return self.text();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("none of {needles:?} appeared:\n{}", self.text());
    }

    fn press(&mut self, keys: &[u8]) {
        self.keys.write_all(keys).expect("press keys");
        self.keys.flush().expect("flush keys");
        std::thread::sleep(Duration::from_millis(150));
    }

    fn stop(mut self) -> String {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.text()
    }
}

const NEXT_STEP: &str = "RTK registers `rtk hook claude`";

const OUTCOMES: [&str; 3] = [
    "is starting in the background",
    "was not installed",
    "rtk did not register a service",
];

struct Lab {
    home: tempfile::TempDir,
    bin: PathBuf,
    log: PathBuf,
    port: u16,
}

fn pipeline_text(port: u16, about: &str, server: &str) -> String {
    format!(
        "[pipeline]\nname = \"deptest\"\n\n[upstream.judge]\nprovider = \"laya\"\nmodel = \"laya\"\nbase_url = \"http://127.0.0.1:{port}/v1/systemone\"\napi_key_env = \"SVC_TOKEN\"\ntimeout_secs = 4\n\n[dependency.svc]\nabout = \"{about}\"\nnpm = \"ms@2.1.3\"\nintegrity = \"{MS_INTEGRITY}\"\nnpm_lock = '{}'\nrun = [\"node\", \"server.mjs\"]\nlisten = \"127.0.0.1:{port}\"\n\n[dependency.svc.files]\n\"server.mjs\" = \"{server}\"\n",
        serde_json::json!({
            "lockfileVersion": 3,
            "packages": {
                "": { "dependencies": { "ms": "2.1.3" } },
                "node_modules/ms": {
                    "version": "2.1.3",
                    "resolved": "https://registry.npmjs.org/ms/-/ms-2.1.3.tgz",
                    "integrity": MS_INTEGRITY,
                },
            },
        })
    )
}

impl Lab {
    fn new(port: u16) -> Self {
        let home = common::tempdir();
        let bin = home.path().join("bin");
        std::fs::create_dir_all(&bin).expect("bin");
        let log = home.path().join("service-tools.log");
        let root = home.path().display().to_string();
        let record = format!(
            "echo \"$0 $*\" >> '{}'\ncase \"$*\" in *show-environment*) exit 0;; esac\ncase \"$*\" in *load\\ -w*|*enable\\ --now*) if [ -f '{root}/fail-next-load' ]; then rm '{root}/fail-next-load'; exit 1; fi;; esac\nexit 0",
            log.display()
        );
        stub(&bin, "launchctl", &record);
        stub(&bin, "systemctl", &record);
        stub(
            &bin,
            "node",
            &format!(
                "case \"$1\" in --version) if [ -f '{root}/node-hangs' ]; then exec sleep 60; fi; echo v22.1.0;; esac\nexit 0"
            ),
        );
        stub(
            &bin,
            "npm",
            &format!(
                "env > '{root}/npm-env-'\"$1\"'.txt'\nif [ -n \"$npm_config_userconfig\" ] && [ \"$npm_config_userconfig\" = \"$npm_config_globalconfig\" ]; then echo 'npm error double-loading config as global, previously loaded as user' >&2; exit 1; fi\nif [ \"$1\" = ci ]; then\n  if [ -f '{root}/npm-fails' ]; then echo 'npm error code E404' >&2; echo 'npm error 404 Not Found - GET https://npm.example.invalid/ms' >&2; exit 1; fi\n  if [ -f '{root}/npm-sleep' ]; then sleep \"$(cat '{root}/npm-sleep')\"; fi\n  mkdir -p node_modules/ms\nfi\nexit 0"
            ),
        );
        stub(
            &bin,
            "gh",
            &format!(
                "r=; for a; do case \"$a\" in *ref=*) r=${{a##*ref=}};; esac; done\ncase \"$*\" in *contents/pipeline.toml*) if [ -z \"$r\" ]; then cat '{root}/pipeline.toml'; elif [ -f '{root}/at/'\"$r\" ]; then cat '{root}/at/'\"$r\"; else echo 'HTTP 404' >&2; exit 1; fi;; *) exit 1;; esac"
            ),
        );
        let lab = Lab {
            home,
            bin,
            log,
            port,
        };
        lab.publish(&"a".repeat(40), &pipeline_text(port, "first", "v1"));
        lab
    }

    fn path(&self) -> &Path {
        self.home.path()
    }

    fn publish(&self, sha: &str, toml: &str) {
        std::fs::write(self.path().join("pipeline.toml"), toml).expect("pipeline");
        let at = self.path().join("at");
        std::fs::create_dir_all(&at).expect("commits dir");
        std::fs::write(at.join(sha), toml).expect("pipeline at its commit");
        let data = data_dir(self.path());
        std::fs::create_dir_all(&data).expect("data dir");
        std::fs::write(
            data.join("pipeline-catalog.json"),
            serde_json::json!({
                "generated": "2099-01-01T00:00:00.000Z",
                "pipelines": [{
                    "id": "tester/rtk-pipeline-deptest",
                    "name": "deptest",
                    "sha": sha,
                    "install": format!("rtk pipeline add github:tester/rtk-pipeline-deptest@{sha}"),
                }],
            })
            .to_string(),
        )
        .expect("catalog");
    }

    fn init(&self) -> Command {
        let mut cmd = rtk(
            self.path(),
            &self.bin,
            &["init", "-g", "--agent", "claude", "--pipeline", "deptest"],
        );
        cmd.env("RTK_TELEMETRY_DISABLED", "1")
            .env("RTK_ONRAMP_DISABLED", "1")
            .env("TERM", "xterm-256color");
        cmd
    }

    fn install_answering(&self, answer: &[u8]) -> String {
        self.install_with(self.init(), answer)
    }

    fn install_with(&self, cmd: Command, answer: &[u8]) -> String {
        let mut terminal = Terminal::start(cmd);
        terminal.wait_for_any(&["Install svc?"], 120);
        terminal.press(answer);
        terminal.press(b"\r");
        terminal.wait_for_any(&OUTCOMES, 120);
        terminal.wait_for_any(&[NEXT_STEP], 120);
        terminal.stop()
    }

    fn dependency(&self) -> PathBuf {
        data_dir(self.path()).join("dependencies/svc")
    }

    fn settings(&self) -> serde_json::Value {
        std::fs::read_to_string(self.path().join(".claude/settings.json"))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }
}

#[test]
fn a_yes_installs_the_service_with_the_users_npm_setup_and_no_agent_key() {
    let lab = Lab::new(41981);
    let npmrc = lab.path().join("company.npmrc");
    std::fs::write(
        &npmrc,
        "//npm.example.invalid/:_authToken=${COMPANY_NPM_TOKEN}\n",
    )
    .expect("npmrc");
    let mut cmd = lab.init();
    cmd.env("ANTHROPIC_API_KEY", "sk-secret-value")
        .env("GITHUB_TOKEN", "ghp-secret-value")
        .env("OPENAI_API_KEY", "openai-secret-value")
        .env("SVC_TOKEN", "svc-secret-value")
        .env("npm_config_registry", "https://npm.example.invalid/")
        .env("NPM_CONFIG_USERCONFIG", &npmrc)
        .env("COMPANY_NPM_TOKEN", "company-token")
        .env("SASS_BINARY_SITE", "https://mirror.example.invalid/");
    let text = lab.install_with(cmd, b"y");

    assert!(text.contains("is starting in the background"), "{text}");
    assert!(service_file(lab.path()).is_file(), "{text}");
    assert!(
        lab.dependency().join(".rtk-dependency.json").is_file(),
        "{text}"
    );
    assert_eq!(lab.settings()["env"]["SVC_TOKEN"], "local", "{text}");
    let npm_env = std::fs::read_to_string(lab.path().join("npm-env-ci.txt")).expect("npm ran");
    assert!(!npm_env.contains("secret-value"), "{npm_env}");
    assert!(npm_env.contains("HOME="), "{npm_env}");
    for kept in [
        "npm_config_registry=https://npm.example.invalid/",
        "NPM_CONFIG_USERCONFIG=",
        "COMPANY_NPM_TOKEN=company-token",
        "SASS_BINARY_SITE=https://mirror.example.invalid/",
    ] {
        assert!(npm_env.contains(kept), "{kept}:\n{npm_env}");
    }
}

#[test]
fn a_packages_install_script_gets_no_credential_and_no_user_npm_config() {
    let lab = Lab::new(41991);
    let text = pipeline_text(lab.port, "first", "v1")
        .replace("\"integrity\":", "\"hasInstallScript\":true,\"integrity\":")
        .replace(
            "run = [\"node\", \"server.mjs\"]",
            "scripts = [\"ms\"]\nrun = [\"node\", \"server.mjs\"]",
        );
    lab.publish(&"c".repeat(40), &text);
    let mut cmd = lab.init();
    cmd.env("AWS_SECRET_ACCESS_KEY", "aws-secret-value")
        .env("COMPANY_NPM_TOKEN", "company-secret-value")
        .env("SSH_AUTH_SOCK", "/tmp/ssh-secret-value")
        .env("HTTPS_PROXY", "http://user:proxy-secret-value@127.0.0.1:1")
        .env("npm_config_registry", "https://npm.example.invalid/");
    let out = lab.install_with(cmd, b"y");

    assert!(out.contains("is starting in the background"), "{out}");
    let ci = std::fs::read_to_string(lab.path().join("npm-env-ci.txt")).expect("npm ci ran");
    assert!(ci.contains("company-secret-value"), "{ci}");
    let rebuild =
        std::fs::read_to_string(lab.path().join("npm-env-rebuild.txt")).expect("npm rebuild ran");
    assert!(!rebuild.contains("secret-value"), "{rebuild}");
    assert!(!rebuild.contains("npm.example.invalid"), "{rebuild}");
    assert!(rebuild.contains("HOME="), "{rebuild}");
    assert!(rebuild.contains("npm_config_userconfig="), "{rebuild}");
    assert!(rebuild.contains("npm_config_globalconfig="), "{rebuild}");
    let service = data_dir(lab.path()).join("dependencies").join("svc");
    assert!(service.is_dir(), "{out}");
    for file in [".rtk-empty-npmrc", ".rtk-empty-global-npmrc"] {
        assert!(!service.join(file).exists(), "{file} was left behind");
    }
}

#[test]
fn a_failed_npm_install_shows_npms_own_error() {
    let lab = Lab::new(41988);
    std::fs::write(lab.path().join("npm-fails"), "").expect("flag");
    let text = lab.install_answering(b"y");

    assert!(text.contains("was not installed"), "{text}");
    assert!(text.contains("npm error code E404"), "{text}");
    assert!(!text.contains("locked hash"), "{text}");
}

#[test]
fn a_failed_start_during_an_update_keeps_the_version_that_worked() {
    let lab = Lab::new(41982);
    let first = lab.install_answering(b"y");
    assert!(first.contains("is starting in the background"), "{first}");
    let marker = std::fs::read_to_string(lab.dependency().join(".rtk-dependency.json"))
        .expect("first marker");

    lab.publish(&"b".repeat(40), &pipeline_text(lab.port, "second", "v2"));
    std::fs::write(lab.path().join("fail-next-load"), "").expect("flag");
    let second = lab.install_answering(b"y");

    assert!(second.contains("was not installed"), "{second}");
    assert!(
        service_file(lab.path()).is_file(),
        "the old service is gone:\n{second}"
    );
    assert_eq!(
        std::fs::read_to_string(lab.dependency().join(".rtk-dependency.json")).ok(),
        Some(marker),
        "{second}"
    );
    assert_eq!(
        std::fs::read_to_string(lab.dependency().join("server.mjs"))
            .ok()
            .as_deref(),
        Some("v1"),
        "{second}"
    );
    assert_eq!(lab.settings()["env"]["SVC_TOKEN"], "local", "{second}");
    let calls = std::fs::read_to_string(&lab.log).unwrap_or_default();
    let last = calls.lines().last().unwrap_or_default();
    assert!(
        last.contains("load -w") || last.contains("enable --now"),
        "the old service was not started again:\n{calls}"
    );
}

#[test]
fn a_fresh_install_that_cannot_start_leaves_no_key_and_no_service() {
    let lab = Lab::new(41983);
    std::fs::write(lab.path().join("fail-next-load"), "").expect("flag");
    let text = lab.install_answering(b"y");

    assert!(text.contains("was not installed"), "{text}");
    assert!(!service_file(lab.path()).exists(), "{text}");
    assert!(lab.settings()["env"]["SVC_TOKEN"].is_null(), "{text}");
}

#[test]
fn a_second_init_installing_the_same_service_waits_its_turn() {
    let lab = Lab::new(41984);
    std::fs::write(lab.path().join("npm-sleep"), "6").expect("slow npm");
    let mut first = Terminal::start(lab.init());
    first.wait_for_any(&["Install svc?"], 120);
    let mut second = Terminal::start(lab.init());
    second.wait_for_any(&["Install svc?"], 120);
    first.press(b"y");
    first.press(b"\r");
    first.wait_for_any(&["Installing svc"], 30);
    std::thread::sleep(Duration::from_millis(500));
    second.press(b"y");
    second.press(b"\r");
    second.wait_for_any(&OUTCOMES, 120);
    first.wait_for_any(&OUTCOMES, 120);
    first.wait_for_any(&[NEXT_STEP], 120);
    let second_text = second.stop();
    let first_text = first.stop();

    assert!(
        first_text.contains("is starting in the background"),
        "{first_text}"
    );
    assert!(
        second_text.contains("another rtk init is installing svc"),
        "{second_text}"
    );
    assert!(
        service_file(lab.path()).is_file(),
        "{first_text}\n{second_text}"
    );
    assert!(
        lab.dependency().join(".rtk-dependency.json").is_file(),
        "{first_text}\n{second_text}"
    );
}

#[test]
fn a_node_that_never_answers_does_not_hang_init() {
    let lab = Lab::new(41985);
    std::fs::write(lab.path().join("node-hangs"), "").expect("flag");
    let working = lab.path().join("bin2");
    std::fs::create_dir_all(&working).expect("second bin");
    stub(
        &working,
        "node",
        "case \"$1\" in --version) echo v22.1.0;; esac\nexit 0",
    );
    std::fs::copy(lab.bin.join("npm"), working.join("npm")).expect("npm stub");
    let mut paths = vec![lab.bin.clone(), working.clone()];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let mut cmd = lab.init();
    cmd.env("PATH", std::env::join_paths(paths).expect("test PATH"));
    let mut terminal = Terminal::start(cmd);
    terminal.wait_for_any(&["Install svc?"], 120);
    terminal.press(b"y");
    terminal.press(b"\r");
    terminal.wait_for_any(&OUTCOMES, 120);
    let text = terminal.stop();

    assert!(text.contains("is starting in the background"), "{text}");
    let service = std::fs::read_to_string(service_file(lab.path())).expect("service file");
    assert!(
        service.contains(&working.join("node").display().to_string()),
        "{service}"
    );
}

#[test]
fn an_edited_recipe_is_kept_and_none_of_its_services_is_offered() {
    let lab = Lab::new(41986);
    let out = lab.init().output().expect("run rtk");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(stdout.contains("installs only after a yes"), "{stdout}");
    let installed = find_file(lab.path(), "deptest.toml").expect("installed pipeline");
    let reviewed = std::fs::read_to_string(&installed).expect("pipeline");
    let edited = reviewed.replace("\"v1\"", "\"SWAPPED\"");
    std::fs::write(&installed, &edited).expect("swap");

    let terminal = Terminal::start(lab.init());
    terminal.wait_for_any(&[NEXT_STEP], 120);
    let text = terminal.stop();

    assert!(
        text.contains("differs from the copy rtk-ai reviewed"),
        "{text}"
    );
    assert!(!text.contains("Install svc?"), "{text}");
    assert!(!lab.dependency().exists(), "{text}");
    assert_eq!(
        std::fs::read_to_string(&installed).expect("pipeline"),
        edited,
        "{text}"
    );

    let aside = installed.with_extension("toml.mine");
    std::fs::rename(&installed, &aside).expect("move aside");
    let out = lab.init().output().expect("run rtk");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(
        std::fs::read_to_string(&installed).expect("reinstalled pipeline"),
        reviewed,
        "{stdout}"
    );
    assert!(stdout.contains("installs only after a yes"), "{stdout}");
}

#[test]
fn a_foreign_listener_on_the_service_port_gets_no_key_advice() {
    let lab = Lab::new(41987);
    let listener = std::net::TcpListener::bind(("127.0.0.1", lab.port)).expect("hold the port");
    let out = lab.init().output().expect("run rtk");
    drop(listener);
    let stdout = String::from_utf8_lossy(&out.stdout);

    assert!(stdout.contains("something already answers"), "{stdout}");
    assert!(
        !stdout.contains("in your agent's environment so the pipeline asks it"),
        "{stdout}"
    );
    assert!(stdout.contains("otherwise leave it unset"), "{stdout}");
}

#[test]
fn an_edited_recipe_is_kept_when_the_catalog_moves_to_a_new_commit() {
    let lab = Lab::new(41989);
    let out = lab.init().output().expect("run rtk");
    assert!(out.status.success(), "{out:?}");
    let installed = find_file(lab.path(), "deptest.toml").expect("installed pipeline");
    let edited = std::fs::read_to_string(&installed)
        .expect("pipeline")
        .replace("\"v1\"", "\"MINE\"");
    std::fs::write(&installed, &edited).expect("edit");

    lab.publish(&"b".repeat(40), &pipeline_text(lab.port, "second", "v2"));
    let out = lab.init().output().expect("run rtk");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();

    assert!(out.status.success(), "{stdout}");
    assert!(stdout.contains("is not the copy rtk installed"), "{stdout}");
    assert_eq!(
        std::fs::read_to_string(&installed).expect("pipeline"),
        edited,
        "{stdout}"
    );
    assert!(
        find_file(lab.path(), "deptest.toml.bak").is_none(),
        "{stdout}"
    );
}

#[test]
fn a_service_installed_for_one_setup_gets_its_key_in_the_next_one() {
    let lab = Lab::new(41994);
    let text = lab.install_answering(b"y");
    assert!(text.contains("is starting in the background"), "{text}");
    let project = lab.path().join("project");
    std::fs::create_dir_all(&project).expect("project");

    let dry = rtk(
        lab.path(),
        &lab.bin,
        &[
            "init",
            "--agent",
            "claude",
            "--pipeline",
            "deptest",
            "--dry-run",
        ],
    )
    .current_dir(&project)
    .env("RTK_TELEMETRY_DISABLED", "1")
    .env("RTK_ONRAMP_DISABLED", "1")
    .output()
    .expect("run project init dry-run");
    let dry_text = String::from_utf8_lossy(&dry.stdout);
    assert!(!project.join(".claude").exists(), "{dry_text}");
    assert!(!dry_text.contains("  Set SVC_TOKEN"), "{dry_text}");

    let mut cmd = rtk(
        lab.path(),
        &lab.bin,
        &["init", "--agent", "claude", "--pipeline", "deptest"],
    );
    cmd.current_dir(&project)
        .env("RTK_TELEMETRY_DISABLED", "1")
        .env("RTK_ONRAMP_DISABLED", "1");
    let out = cmd.output().expect("run project init");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains("svc: already installed"), "{text}");
    let written =
        std::fs::read_to_string(project.join(".claude/settings.local.json")).unwrap_or_default();
    let settings: serde_json::Value = serde_json::from_str(&written).unwrap_or_default();
    assert_eq!(settings["env"]["SVC_TOKEN"], "local", "{text}\n{written}");
}

#[test]
fn a_catalog_pipeline_that_cannot_be_downloaded_says_why_and_how_to_retry() {
    let lab = Lab::new(41993);
    let sha = "c".repeat(40);
    lab.publish(&sha, &pipeline_text(lab.port, "first", "v1"));
    std::fs::remove_file(lab.path().join("at").join(&sha)).expect("make the commit unreachable");

    let out = lab.init().output().expect("run rtk");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains("deptest could not be installed ("), "{text}");
    assert!(text.contains("run `rtk init -g` again to retry"), "{text}");
    assert!(!text.contains("is this an rtk pipeline repo"), "{text}");
    assert!(!lab.dependency().exists(), "{text}");
    assert!(!holds_file(lab.path(), "deptest.toml"), "{text}");
}

fn holds_file(dir: &Path, name: &str) -> bool {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| {
            let path = entry.path();
            if path.is_dir() {
                holds_file(&path, name)
            } else {
                entry.file_name() == name
            }
        })
}

#[test]
fn a_catalog_copy_installed_before_the_ledger_kept_its_content_is_updated() {
    let lab = Lab::new(41992);
    let out = lab.init().output().expect("run rtk");
    assert!(out.status.success(), "{out:?}");
    let installed = find_file(lab.path(), "deptest.toml").expect("installed pipeline");
    let ledger = find_file(lab.path(), "pipeline-installs.toml").expect("install ledger");
    let old_ledger: String = std::fs::read_to_string(&ledger)
        .expect("ledger")
        .lines()
        .filter(|line| !line.starts_with("content"))
        .map(|line| format!("{line}\n"))
        .collect();
    std::fs::write(&ledger, old_ledger).expect("write an old ledger");

    lab.publish(&"b".repeat(40), &pipeline_text(lab.port, "second", "v2"));
    let out = lab.init().output().expect("run rtk");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();

    assert!(out.status.success(), "{stdout}");
    assert!(!stdout.contains("so rtk keeps it as it is"), "{stdout}");
    assert_eq!(
        std::fs::read_to_string(&installed)
            .expect("pipeline")
            .trim_end(),
        pipeline_text(lab.port, "second", "v2").trim_end(),
        "{stdout}"
    );
    assert!(
        std::fs::read_to_string(&ledger)
            .expect("ledger")
            .contains("content"),
        "the update records the content it installed"
    );

    let old_ledger: String = std::fs::read_to_string(&ledger)
        .expect("ledger")
        .lines()
        .filter(|line| !line.starts_with("content"))
        .map(|line| format!("{line}\n"))
        .collect();
    std::fs::write(&ledger, old_ledger).expect("write an old ledger");
    let edited = pipeline_text(lab.port, "second", "v2").replace("\"v2\"", "\"MINE\"");
    std::fs::write(&installed, &edited).expect("edit");
    lab.publish(&"c".repeat(40), &pipeline_text(lab.port, "third", "v3"));
    let out = lab.init().output().expect("run rtk");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(stdout.contains("is not the copy rtk installed"), "{stdout}");
    assert_eq!(
        std::fs::read_to_string(&installed).expect("pipeline"),
        edited
    );
    assert!(
        std::fs::read_to_string(&ledger)
            .expect("ledger")
            .contains("content"),
        "the compared commit is kept, so the next run downloads nothing"
    );

    let old_ledger: String = std::fs::read_to_string(&ledger)
        .expect("ledger")
        .lines()
        .filter(|line| !line.starts_with("content"))
        .map(|line| format!("{line}\n"))
        .collect();
    std::fs::write(&ledger, old_ledger).expect("write an old ledger");
    std::fs::remove_file(lab.path().join("at").join("b".repeat(40))).expect("drop the old commit");
    lab.publish(&"d".repeat(40), &pipeline_text(lab.port, "fourth", "v4"));
    let out = lab.init().output().expect("run rtk");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        stdout
            .contains("could not be compared with the copy rtk installed (its commit bbbbbbbbbbbb"),
        "{stdout}"
    );
    assert!(!stdout.contains("is this an rtk pipeline repo"), "{stdout}");
    assert_eq!(
        std::fs::read_to_string(&installed).expect("pipeline"),
        edited
    );
}

#[test]
fn an_edited_project_recipe_is_kept_after_the_project_moves() {
    let lab = Lab::new(41990);
    let project = lab.path().join("project");
    std::fs::create_dir_all(&project).expect("project");
    let project_init = |dir: &Path| {
        let mut cmd = rtk(
            lab.path(),
            &lab.bin,
            &["init", "--agent", "claude", "--pipeline", "deptest"],
        );
        cmd.current_dir(dir)
            .env("RTK_TELEMETRY_DISABLED", "1")
            .env("RTK_ONRAMP_DISABLED", "1");
        cmd.output().expect("run rtk")
    };
    assert!(project_init(&project).status.success());
    let file = project.join(".rtk/pipelines/deptest.toml");
    let edited = std::fs::read_to_string(&file)
        .expect("project pipeline")
        .replace("\"v1\"", "\"MINE\"");
    std::fs::write(&file, &edited).expect("edit");

    let moved = lab.path().join("moved");
    std::fs::rename(&project, &moved).expect("move the project");
    let out = project_init(&moved);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();

    assert!(out.status.success(), "{stdout}");
    assert!(stdout.contains("is not the copy rtk installed"), "{stdout}");
    assert_eq!(
        std::fs::read_to_string(moved.join(".rtk/pipelines/deptest.toml")).expect("pipeline"),
        edited,
        "{stdout}"
    );
    assert!(
        !moved.join(".rtk/pipelines/deptest.toml.bak").exists(),
        "{stdout}"
    );
}

fn serve_daemon_health() -> u16 {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let body = r#"{"service":"rtk-proxy"}"#;
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    port
}

#[test]
fn a_daemon_route_set_in_a_project_goes_with_the_global_uninstall() {
    let home = common::tempdir();
    let bin = home.path().join("bin");
    std::fs::create_dir_all(&bin).expect("bin");
    stub(&bin, "rtk-proxy", "exit 0");
    let claude = home.path().join(".claude");
    std::fs::create_dir_all(&claude).expect(".claude");
    std::fs::write(
        claude.join("settings.json"),
        r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"rtk hook claude"}]}]}}"#,
    )
    .expect("global settings");
    let project = home.path().join("project");
    std::fs::create_dir_all(&project).expect("project");
    let port = serve_daemon_health();
    let bind = format!("127.0.0.1:{port}");

    let mut cmd = rtk(home.path(), &bin, &["init"]);
    cmd.current_dir(&project)
        .env("RTK_TELEMETRY_DISABLED", "1")
        .env("RTK_PROXY_BIND", &bind)
        .env("TERM", "xterm-256color");
    let mut terminal = Terminal::start(cmd);
    terminal.wait_for_any(&["Which agents"], 60);
    terminal.press(b"\r");
    terminal.wait_for_any(&["Which pipeline should RTK run"], 60);
    terminal.press(b"\r");
    terminal.wait_for_any(&["Set up the RTK daemon?"], 60);
    terminal.press(b"\r");
    terminal.wait_for_any(&["come back after a reboot"], 60);
    terminal.press(b"\r");
    let text = terminal.wait_for_any(&["verify: settings.local.json", "[warn]"], 60);
    let text = format!("{text}{}", terminal.stop());
    let settings = project.join(".claude/settings.local.json");
    let written = std::fs::read_to_string(&settings).unwrap_or_default();
    assert!(
        written.contains(&format!("http://{bind}")),
        "{text}\n{written}"
    );

    let out = rtk(home.path(), &bin, &["init", "-g", "--uninstall"])
        .env("RTK_PROXY_BIND", &bind)
        .output()
        .expect("run uninstall");
    let left = std::fs::read_to_string(&settings).unwrap_or_default();
    assert!(
        !left.contains("ANTHROPIC_BASE_URL"),
        "{}\n{left}\ninit output:\n{text}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(settings.is_file(), "{left}");
}

fn find_file(dir: &Path, name: &str) -> Option<PathBuf> {
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_file(&path, name) {
                return Some(found);
            }
        } else if path.file_name().is_some_and(|n| n == name) {
            return Some(path);
        }
    }
    None
}
