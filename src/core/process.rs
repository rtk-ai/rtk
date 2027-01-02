//! Process and download helpers for the rtk-proxy binary rtk installs: find the
//! copies of a program that are running, stop one, and save a download while
//! hashing it.

use crate::core::child_command::ChildCommand;
use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::Path;

pub(crate) fn command_for(program: &Path) -> Result<ChildCommand> {
    let name = program
        .to_str()
        .with_context(|| format!("{} is not a UTF-8 path", program.display()))?;
    Ok(crate::core::utils::resolved_command(name))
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
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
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
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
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
pub(crate) fn pid_alive(pid: u32) -> Option<bool> {
    use rustix::process::{Pid, test_kill_process};
    let pid = i32::try_from(pid).ok().and_then(Pid::from_raw)?;
    Some(match test_kill_process(pid) {
        Ok(()) => true,
        Err(e) => e == rustix::io::Errno::PERM,
    })
}

#[cfg(not(unix))]
pub(crate) fn pid_alive(_pid: u32) -> Option<bool> {
    None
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
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn terminate(_pid: u32, _force: bool) -> bool {
    false
}
