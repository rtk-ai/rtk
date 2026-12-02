//! Fetches the `rtk-proxy` daemon of this rtk's version into rtk's data folder, for `rtk init -g`
//! when the user sets the daemon up and it is not installed, or when the copy rtk fetched earlier
//! no longer matches rtk. The archive comes from the GitHub release of rtk's own version; it must
//! match that release's `checksums.txt` and report that version before it replaces anything.

use crate::core::{deps, http, user_dirs};
use crate::llm_proxy::PROXY_BIN;
use anyhow::{Context, Result};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const RELEASES: &str = "https://github.com/rtk-ai/rtk/releases/download";
const MAX_ARCHIVE: u64 = 256 * 1024 * 1024;
const MAX_CHECKSUMS: u64 = 1024 * 1024;
const LICENSES: [&str; 2] = ["LICENSE", "LICENSE-ENGINE"];
const WORK_PREFIX: &str = ".rtk-proxy-download-";
const ABANDONED_AFTER: Duration = Duration::from_secs(60 * 60);
const VERSION_TIMEOUT: Duration = Duration::from_secs(3);

pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

pub fn asset() -> Option<&'static str> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("rtk-proxy-aarch64-apple-darwin.tar.gz")
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some("rtk-proxy-x86_64-apple-darwin.tar.gz")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some("rtk-proxy-aarch64-unknown-linux-musl.tar.gz")
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("rtk-proxy-x86_64-unknown-linux-musl.tar.gz")
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Some("rtk-proxy-x86_64-pc-windows-msvc.zip")
    } else {
        None
    }
}

pub fn managed_binary() -> Option<PathBuf> {
    user_dirs::data().map(|dir| dir.join("bin").join(PROXY_BIN))
}

pub fn is_managed(bin: &Path) -> bool {
    managed_binary().is_some_and(|managed| managed == bin)
}

pub fn reported_version(bin: &Path) -> Option<String> {
    reported_version_within(bin, VERSION_TIMEOUT)
}

fn reported_version_within(bin: &Path, timeout: Duration) -> Option<String> {
    // nosemgrep: dynamic-command-execution — the rtk-proxy rtk's own locator found, or the one it just verified against checksums.txt, run for --version only
    let mut child = Command::new(bin)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(2)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    if !status.success() {
        return None;
    }
    let mut text = String::new();
    child.stdout.take()?.read_to_string(&mut text).ok()?;
    let mut words = text.split_whitespace();
    if words.next()? != "rtk-proxy" {
        return None;
    }
    words.next().map(str::to_string)
}

pub fn install() -> Result<PathBuf> {
    let asset = asset().context("no rtk-proxy is published for this computer")?;
    let dest = managed_binary().context("could not resolve rtk's data folder")?;
    install_from(RELEASES, version(), asset, &dest)?;
    Ok(dest)
}

pub fn remove(dry_run: bool) -> Result<Vec<String>> {
    let Some(bin) = managed_binary() else {
        return Ok(Vec::new());
    };
    remove_from(&bin, service_definition().as_deref(), dry_run)
}

fn remove_from(bin: &Path, definition: Option<&Path>, dry_run: bool) -> Result<Vec<String>> {
    let Some(dir) = bin.parent() else {
        return Ok(Vec::new());
    };
    let mut done = Vec::new();
    if bin.is_file()
        && let Some(service) = service_running(bin, definition)
    {
        if !dry_run {
            uninstall_service(bin)?;
        }
        done.push(format!(
            "rtk-proxy background service: removed {service} (it ran the copy rtk downloaded)"
        ));
    }
    let copies = [bin.to_path_buf(), replaced_copy(bin)];
    let running: Vec<u32> = copies
        .iter()
        .filter(|copy| copy.is_file())
        .flat_map(|copy| deps::processes_running(copy))
        .collect();
    if !running.is_empty() {
        if !dry_run {
            stop_processes(&copies, &running)?;
        }
        done.push("rtk-proxy downloaded by rtk: stopped the running daemon".to_string());
    }
    let present: Vec<PathBuf> = copies
        .into_iter()
        .chain(LICENSES.iter().map(|name| license_path(dir, name)))
        .filter(|file| file.is_file())
        .collect();
    if !dry_run {
        for file in &present {
            std::fs::remove_file(file).with_context(|| format!("remove {}", file.display()))?;
        }
        let _ = std::fs::remove_dir(dir);
    }
    done.extend(
        present
            .iter()
            .map(|file| format!("rtk-proxy downloaded by rtk: removed {}", file.display())),
    );
    Ok(done)
}

#[cfg(target_os = "macos")]
fn service_definition() -> Option<PathBuf> {
    user_dirs::home().map(|home| {
        home.join("Library")
            .join("LaunchAgents")
            .join("app.rtk-ai.rtk-proxy.plist")
    })
}

#[cfg(all(unix, not(target_os = "macos")))]
fn service_definition() -> Option<PathBuf> {
    user_dirs::config()
        .and_then(|rtk| rtk.parent().map(Path::to_path_buf))
        .map(|config| {
            config
                .join("systemd")
                .join("user")
                .join("rtk-proxy.service")
        })
}

#[cfg(not(unix))]
fn service_definition() -> Option<PathBuf> {
    None
}

fn service_running(bin: &Path, definition: Option<&Path>) -> Option<String> {
    let wanted = bin.to_string_lossy();
    match definition {
        Some(file) => std::fs::read_to_string(file)
            .is_ok_and(|text| text.contains(wanted.as_ref()))
            .then(|| file.display().to_string()),
        None => scheduled_task_runs(&wanted).then(|| "its Task Scheduler task".to_string()),
    }
}

#[cfg(windows)]
fn scheduled_task_runs(bin: &str) -> bool {
    let Ok(out) = crate::core::utils::resolved_command("schtasks")
        .args(["/Query", "/XML"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return false;
    };
    let text = match out.stdout.as_slice() {
        [0xFF, 0xFE, rest @ ..] => {
            let units: Vec<u16> = rest
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect();
            String::from_utf16_lossy(&units)
        }
        bytes => String::from_utf8_lossy(bytes).into_owned(),
    };
    text.to_lowercase().contains(&bin.to_lowercase())
}

#[cfg(not(windows))]
fn scheduled_task_runs(_bin: &str) -> bool {
    false
}

fn uninstall_service(bin: &Path) -> Result<()> {
    let out = deps::command_for(bin)?
        .args(["service", "uninstall"])
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("run {} service uninstall", bin.display()))?;
    if !out.status.success() {
        anyhow::bail!(
            "`{} service uninstall` failed, so its background service still points at it: {}",
            bin.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

fn stop_processes(copies: &[PathBuf], running: &[u32]) -> Result<()> {
    let still = || -> Vec<u32> {
        copies
            .iter()
            .flat_map(|copy| deps::processes_running(copy))
            .filter(|pid| running.contains(pid))
            .collect()
    };
    for (force, wait) in [
        (false, Duration::from_secs(5)),
        (true, Duration::from_secs(2)),
    ] {
        for pid in still() {
            deps::terminate(pid, force);
        }
        let deadline = Instant::now() + wait;
        while !still().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        if still().is_empty() {
            return Ok(());
        }
    }
    anyhow::bail!(
        "the rtk-proxy rtk downloaded is still running (process {}), so it was not removed",
        still()
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn license_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("rtk-proxy-{name}"))
}

fn install_from(base: &str, version: &str, asset: &str, dest: &Path) -> Result<()> {
    let release = format!("{base}/v{version}");
    let sums_url = format!("{release}/checksums.txt");
    let mut response = http::get_release_asset(&sums_url)
        .with_context(|| format!("no rtk-proxy release found for rtk {version}"))?;
    let sums = http::read_text_lossy(&mut response, MAX_CHECKSUMS)
        .with_context(|| format!("read {sums_url}"))?;
    let expected =
        expected_sha256(&sums, asset).with_context(|| format!("{sums_url} lists no {asset}"))?;
    let dir = dest
        .parent()
        .context("the rtk-proxy destination has no folder")?;
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    clear_abandoned_downloads(dir, ABANDONED_AFTER);
    let work = dir.join(format!("{WORK_PREFIX}{}", std::process::id()));
    if work.exists() {
        std::fs::remove_dir_all(&work).with_context(|| format!("clear {}", work.display()))?;
    }
    std::fs::create_dir(&work).with_context(|| format!("create {}", work.display()))?;
    let outcome = unpack_verified(&release, version, asset, &expected, &work, dest);
    let _ = std::fs::remove_dir_all(&work);
    outcome
}

fn clear_abandoned_downloads(dir: &Path, older_than: Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let abandoned = entry.file_name().to_string_lossy().starts_with(WORK_PREFIX)
            && entry.file_type().is_ok_and(|kind| kind.is_dir())
            && entry
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|at| at.elapsed().ok())
                .is_some_and(|age| age >= older_than);
        if abandoned {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn unpack_verified(
    release: &str,
    version: &str,
    asset: &str,
    expected: &str,
    work: &Path,
    dest: &Path,
) -> Result<()> {
    let url = format!("{release}/{asset}");
    let archive = work.join(asset);
    let actual = deps::save_response(http::get_release_asset(&url)?, &url, &archive, MAX_ARCHIVE)?;
    if !actual.eq_ignore_ascii_case(expected) {
        anyhow::bail!(
            "{asset} does not match the checksum published with rtk {version}; nothing was installed"
        );
    }
    let status = Command::new("tar")
        .arg("--no-same-owner")
        .arg("-xf")
        .arg(&archive)
        .arg("-C")
        .arg(work)
        .status()
        .context("run tar to unpack rtk-proxy")?;
    if !status.success() {
        anyhow::bail!("could not unpack {asset}");
    }
    let unpacked = work.join(PROXY_BIN);
    if !unpacked.is_file() {
        anyhow::bail!("{asset} holds no {PROXY_BIN}");
    }
    deps::make_executable(&unpacked)?;
    match reported_version(&unpacked) {
        Some(found) if found == version => {}
        Some(found) => anyhow::bail!(
            "the downloaded rtk-proxy reports version {found}, not {version}; nothing was installed"
        ),
        None => anyhow::bail!(
            "the downloaded rtk-proxy does not run on this computer; nothing was installed"
        ),
    }
    let dir = dest
        .parent()
        .context("the rtk-proxy destination has no folder")?;
    replace_binary(&unpacked, dest)?;
    for name in LICENSES {
        let from = work.join(name);
        if from.is_file() {
            let to = license_path(dir, name);
            std::fs::rename(&from, &to).with_context(|| format!("install {}", to.display()))?;
        }
    }
    Ok(())
}

fn replaced_copy(dest: &Path) -> PathBuf {
    dest.with_extension("old")
}

fn replace_binary(new: &Path, dest: &Path) -> Result<()> {
    let direct = std::fs::rename(new, dest);
    if direct.is_ok() || !cfg!(windows) || !dest.exists() {
        return direct.with_context(|| format!("install {}", dest.display()));
    }
    let aside = replaced_copy(dest);
    let _ = std::fs::remove_file(&aside);
    std::fs::rename(dest, &aside)
        .with_context(|| format!("move the running {} aside", dest.display()))?;
    if let Err(e) = std::fs::rename(new, dest) {
        let _ = std::fs::rename(&aside, dest);
        return Err(e).with_context(|| format!("install {}", dest.display()));
    }
    let _ = std::fs::remove_file(&aside);
    Ok(())
}

fn expected_sha256(sums: &str, asset: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?.trim_start_matches('*');
        (name == asset && hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()))
            .then(|| hash.to_ascii_lowercase())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_download_folder_an_interrupted_run_left_is_cleared() {
        let tmp = crate::core::test_isolation::tempdir();
        let left = tmp.path().join(format!("{WORK_PREFIX}4242"));
        std::fs::create_dir_all(left.join("unpacked")).expect("left folder");
        let other = tmp.path().join("rtk-proxy-LICENSE");
        std::fs::write(&other, "license").expect("license");
        clear_abandoned_downloads(tmp.path(), ABANDONED_AFTER);
        assert!(
            left.is_dir(),
            "a recent folder may belong to a run in progress"
        );
        clear_abandoned_downloads(tmp.path(), Duration::ZERO);
        assert!(!left.exists());
        assert!(other.is_file());
    }

    #[test]
    fn checksums_name_the_asset_they_hash() {
        let hash = "a".repeat(64);
        let other = "b".repeat(64);
        let sums = format!(
            "{other}  rtk-aarch64-apple-darwin.tar.gz\n{hash}  rtk-proxy-aarch64-apple-darwin.tar.gz\n{other} *rtk-proxy-x86_64-pc-windows-msvc.zip\nnot-a-hash  rtk-proxy-x86_64-apple-darwin.tar.gz\n"
        );
        assert_eq!(
            expected_sha256(&sums, "rtk-proxy-aarch64-apple-darwin.tar.gz"),
            Some(hash)
        );
        assert_eq!(
            expected_sha256(&sums, "rtk-proxy-x86_64-pc-windows-msvc.zip"),
            Some(other)
        );
        assert_eq!(
            expected_sha256(&sums, "rtk-proxy-x86_64-apple-darwin.tar.gz"),
            None
        );
        assert_eq!(expected_sha256(&sums, "rtk-proxy-riscv.tar.gz"), None);
    }

    #[cfg(unix)]
    #[test]
    fn removing_rtk_proxy_first_removes_the_service_that_runs_it() {
        let tmp = crate::core::test_isolation::tempdir();
        let bin = tmp.path().join("bin").join(PROXY_BIN);
        std::fs::create_dir_all(bin.parent().expect("bin folder")).expect("bin folder");
        let definition = tmp.path().join("rtk-proxy.service");
        let marker = tmp.path().join("uninstalled");
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\nif [ \"$1 $2\" = \"service uninstall\" ]; then rm -f '{}'; : > '{}'; fi\n",
                definition.display(),
                marker.display()
            ),
        )
        .expect("stub");
        deps::make_executable(&bin).expect("executable");
        std::fs::write(&definition, format!("ExecStart={} start\n", bin.display()))
            .expect("definition");

        let planned = remove_from(&bin, Some(&definition), true).expect("dry run");
        assert!(planned[0].starts_with("rtk-proxy background service: removed"));
        assert!(definition.is_file() && bin.is_file() && !marker.exists());

        remove_from(&bin, Some(&definition), false).expect("remove");
        assert!(marker.is_file());
        assert!(!definition.exists());
        assert!(!bin.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_service_that_runs_another_rtk_proxy_is_left_alone() {
        let tmp = crate::core::test_isolation::tempdir();
        let bin = tmp.path().join("bin").join(PROXY_BIN);
        std::fs::create_dir_all(bin.parent().expect("bin folder")).expect("bin folder");
        std::fs::write(&bin, "#!/bin/sh\nexit 1\n").expect("stub");
        let definition = tmp.path().join("rtk-proxy.service");
        std::fs::write(&definition, "ExecStart=/opt/homebrew/bin/rtk-proxy start\n")
            .expect("definition");
        let done = remove_from(&bin, Some(&definition), false).expect("remove");
        assert_eq!(done.len(), 1, "{done:?}");
        assert!(definition.is_file());
        assert!(!bin.exists());
    }

    #[test]
    fn a_copy_that_is_not_running_is_replaced_in_place() {
        let tmp = crate::core::test_isolation::tempdir();
        let dest = tmp.path().join(PROXY_BIN);
        let new = tmp.path().join("new");
        std::fs::write(&dest, "old").expect("old copy");
        std::fs::write(&new, "new").expect("new copy");
        replace_binary(&new, &dest).expect("replace");
        assert_eq!(std::fs::read_to_string(&dest).expect("read"), "new");
        assert!(!replaced_copy(&dest).exists());
        assert!(!new.exists());
    }

    #[cfg(unix)]
    const STAND_IN: &str = "RTK_TEST_STAND_IN_DAEMON";

    #[cfg(unix)]
    #[test]
    fn a_stand_in_daemon_runs_only_when_asked() {
        if std::env::var_os(STAND_IN).is_some() {
            std::thread::sleep(Duration::from_secs(30));
        }
    }

    #[cfg(unix)]
    #[test]
    fn removing_rtk_proxy_stops_the_copy_that_runs() {
        let tmp = crate::core::test_isolation::tempdir();
        let bin = tmp.path().join("bin").join(PROXY_BIN);
        std::fs::create_dir_all(bin.parent().expect("bin folder")).expect("bin folder");
        let exe = std::env::current_exe().expect("the test executable");
        std::os::unix::fs::symlink(&exe, &bin).expect("link the test executable");
        let (_, module) = module_path!()
            .split_once("::")
            .expect("a module inside the crate");
        let mut daemon = deps::command_for(&bin)
            .expect("command")
            .arg("--exact")
            .arg(format!("{module}::a_stand_in_daemon_runs_only_when_asked"))
            .env(STAND_IN, "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn");
        let started = Instant::now();
        while deps::processes_running(&bin).is_empty() && started.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(deps::processes_running(&bin), vec![daemon.id()]);

        let done = remove_from(&bin, None, false).expect("remove");
        let _ = daemon.wait();
        assert!(
            done.iter()
                .any(|line| line.contains("stopped the running daemon"))
        );
        assert!(deps::processes_running(&bin).is_empty());
        assert!(!bin.exists());
    }

    #[cfg(unix)]
    mod served {
        use super::super::*;
        use sha2::{Digest, Sha256};
        use std::collections::HashMap;
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        const ASSET: &str = "rtk-proxy-test.tar.gz";

        #[test]
        fn a_daemon_that_does_not_answer_its_version_reports_none() {
            let tmp = crate::core::test_isolation::tempdir();
            let bin = tmp.path().join(PROXY_BIN);
            std::fs::write(&bin, "#!/bin/sh\nexec sleep 30\n").expect("write stub daemon");
            deps::make_executable(&bin).expect("make stub executable");
            let started = Instant::now();
            assert_eq!(
                reported_version_within(&bin, Duration::from_millis(300)),
                None
            );
            assert!(started.elapsed() < Duration::from_secs(5));
            std::fs::write(&bin, "#!/bin/sh\necho \"rtk-proxy 9.9.9\"\n")
                .expect("write stub daemon");
            assert_eq!(
                reported_version_within(&bin, Duration::from_secs(5)).as_deref(),
                Some("9.9.9")
            );
        }

        fn archive(root: &Path, reports: &str) -> Vec<u8> {
            let src = root.join("src");
            std::fs::create_dir_all(&src).expect("create archive source");
            let bin = src.join(PROXY_BIN);
            std::fs::write(&bin, format!("#!/bin/sh\necho \"rtk-proxy {reports}\"\n"))
                .expect("write stub daemon");
            deps::make_executable(&bin).expect("make stub executable");
            for name in LICENSES {
                std::fs::write(src.join(name), name).expect("write licence");
            }
            let out = root.join(ASSET);
            let status = Command::new("tar")
                .arg("-czf")
                .arg(&out)
                .arg("-C")
                .arg(&src)
                .args([PROXY_BIN, "LICENSE", "LICENSE-ENGINE"])
                .status()
                .expect("run tar");
            assert!(status.success());
            std::fs::read(&out).expect("read archive")
        }

        fn serve(files: HashMap<String, Vec<u8>>) -> String {
            // nosemgrep: raw-socket-usage -- test-only stand-in for the GitHub release download
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
            let base = format!("http://{}", listener.local_addr().expect("server address"));
            std::thread::spawn(move || {
                for stream in listener.incoming().take(8) {
                    let Ok(mut stream) = stream else { continue };
                    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                    let mut request = String::new();
                    if reader.read_line(&mut request).is_err() {
                        continue;
                    }
                    let mut header = String::new();
                    while reader.read_line(&mut header).is_ok_and(|n| n > 2) {
                        header.clear();
                    }
                    let path = request.split_whitespace().nth(1).unwrap_or("/");
                    let (status, body) = match files.get(path) {
                        Some(body) => ("200 OK", body.clone()),
                        None => ("404 Not Found", Vec::new()),
                    };
                    let head = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&body);
                }
            });
            base
        }

        fn release(bytes: Vec<u8>, listed: &str) -> String {
            let mut files = HashMap::new();
            files.insert(
                "/v9.9.9/checksums.txt".to_string(),
                format!("{listed}  {ASSET}\n").into_bytes(),
            );
            files.insert(format!("/v9.9.9/{ASSET}"), bytes);
            serve(files)
        }

        fn sha(bytes: &[u8]) -> String {
            Sha256::digest(bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect()
        }

        #[test]
        fn a_release_archive_is_installed_once_its_checksum_and_version_match() {
            let tmp = crate::core::test_isolation::tempdir();
            let bytes = archive(tmp.path(), "9.9.9");
            let listed = sha(&bytes);
            let base = release(bytes, &listed);
            let dest = tmp.path().join("data/bin").join(PROXY_BIN);
            install_from(&base, "9.9.9", ASSET, &dest).expect("install");
            assert_eq!(reported_version(&dest).as_deref(), Some("9.9.9"));
            let dir = dest.parent().expect("bin folder");
            assert!(dir.join("rtk-proxy-LICENSE-ENGINE").is_file());
            let left: Vec<_> = std::fs::read_dir(dir)
                .expect("list bin folder")
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with('.'))
                .collect();
            assert!(left.is_empty(), "download folder left behind: {left:?}");
        }

        #[test]
        fn an_archive_that_does_not_match_its_checksum_is_not_installed() {
            let tmp = crate::core::test_isolation::tempdir();
            let bytes = archive(tmp.path(), "9.9.9");
            let base = release(bytes, &"0".repeat(64));
            let dest = tmp.path().join("data/bin").join(PROXY_BIN);
            let err = install_from(&base, "9.9.9", ASSET, &dest).expect_err("refused");
            assert!(format!("{err:#}").contains("does not match the checksum"));
            assert!(!dest.exists());
        }

        #[test]
        fn a_binary_reporting_another_version_does_not_replace_the_installed_one() {
            let tmp = crate::core::test_isolation::tempdir();
            let bytes = archive(tmp.path(), "9.9.8");
            let listed = sha(&bytes);
            let base = release(bytes, &listed);
            let dest = tmp.path().join("data/bin").join(PROXY_BIN);
            std::fs::create_dir_all(dest.parent().expect("bin folder")).expect("create bin");
            std::fs::write(&dest, "kept").expect("write installed copy");
            let err = install_from(&base, "9.9.9", ASSET, &dest).expect_err("refused");
            assert!(format!("{err:#}").contains("reports version 9.9.8"));
            assert_eq!(std::fs::read_to_string(&dest).expect("read"), "kept");
        }

        #[test]
        fn a_version_without_a_release_installs_nothing() {
            let tmp = crate::core::test_isolation::tempdir();
            let base = serve(HashMap::new());
            let dest = tmp.path().join("data/bin").join(PROXY_BIN);
            let err = install_from(&base, "9.9.9", ASSET, &dest).expect_err("refused");
            assert!(format!("{err:#}").contains("no rtk-proxy release found for rtk 9.9.9"));
            assert!(!dest.exists());
        }
    }

    #[test]
    #[ignore = "downloads the published v1.2.1 rtk-proxy from GitHub"]
    fn the_published_rtk_proxy_installs() {
        let tmp = crate::core::test_isolation::tempdir();
        let dest = tmp.path().join("bin").join(PROXY_BIN);
        install_from(
            RELEASES,
            "1.2.1",
            asset().expect("a published target"),
            &dest,
        )
        .expect("install the v1.2.1 rtk-proxy");
        assert_eq!(reported_version(&dest).as_deref(), Some("1.2.1"));
    }
}
