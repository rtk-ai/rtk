//! Self-update (#995): download a release, check it, and put it in the place of
//! the installed binary.
//!
//! One path installs a release, whoever asks: `rtk update` and the automatic
//! install of [`crate::core::version_check`] both go through
//! [`install_release`], so neither can skip a step.
//! 1. The release's `checksums.txt` names the archive for this platform and its
//!    SHA-256.
//! 2. The archive is downloaded and its SHA-256 compared.
//! 3. The binary is written beside the installed one and run once
//!    (`--version`): it must start on this machine and report the release.
//! 4. It is renamed over the installed one, which is kept until that worked and
//!    put back if it did not.
//!
//! The checksum comes from the same release as the archive, as it does for
//! `install.sh`: it catches a damaged or truncated download, not a compromised
//! release.
//!
//! Only a binary nothing else owns is replaced. One that Homebrew, winget, cargo
//! or a system package put there is left to its owner ([`refusal`]).

use crate::core::{http, user_dirs};
use anyhow::{Context, Result, bail};
use base16ct::HexDisplay;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

const DOWNLOAD_BASE: &str = "https://github.com/rtk-ai/rtk/releases/download";
const BINARY_NAME: &str = "rtk";
const CHECKSUMS_FILE: &str = "checksums.txt";
/// `checksums.txt` is a few kilobytes.
const MAX_CHECKSUMS_BYTES: u64 = 1024 * 1024;
/// An archive is under 10 MB today; the limit only stops a runaway download.
const MAX_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;
/// The unpacked archive, so a small gzip cannot fill the memory.
const MAX_UNPACKED_BYTES: u64 = 512 * 1024 * 1024;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const LOCK_FILE: &str = "update.lock";
/// An install takes seconds: a lock older than this was left by one that died.
const STALE_LOCK_SECS: u64 = 3600;
const TAR_BLOCK: usize = 512;

// ── Who owns the binary ───────────────────────────────────────

/// Who put the binary where it is, as far as its path tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallKind {
    Homebrew,
    Winget,
    /// `cargo install`, a build tree, Nix.
    SourceBuild,
    /// Where the deb and rpm packages install it.
    SystemPackage,
    /// `install.sh`, or an archive unpacked by hand.
    Standalone,
}

pub fn install_kind(exe: &str) -> InstallKind {
    let path = exe.replace('\\', "/");
    if path.contains("/Cellar/") {
        InstallKind::Homebrew
    } else if path.contains("/WinGet/") {
        InstallKind::Winget
    } else if path.contains("/.cargo/bin/")
        || path.contains("/target/release/")
        || path.contains("/target/debug/")
        || path.starts_with("/nix/store/")
    {
        InstallKind::SourceBuild
    } else if path.starts_with("/usr/bin/") || path.starts_with("/bin/") {
        InstallKind::SystemPackage
    } else {
        InstallKind::Standalone
    }
}

/// Why rtk does not replace this installation itself, if it does not.
pub fn refusal(kind: InstallKind, windows: bool) -> Option<&'static str> {
    match kind {
        InstallKind::Homebrew => Some("Homebrew installed it"),
        InstallKind::Winget => Some("winget installed it"),
        InstallKind::SourceBuild => Some("it was built from source"),
        InstallKind::SystemPackage => Some("a system package owns it"),
        InstallKind::Standalone if windows => {
            Some("replacing the installed binary is not supported on Windows")
        }
        InstallKind::Standalone => None,
    }
}

// ── Which archive ─────────────────────────────────────────────

/// Whether `tag` is a plain release tag (`v1.4.0`). It comes from a server's
/// answer and goes into a download address.
pub fn is_plain_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag.len() <= 64
        && tag
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
}

/// The archives that can replace a binary built for `os` / `arch`, preferred
/// first. `full_edition` is the default build; the other is the `rtk-oss` one.
fn asset_candidates(os: &str, arch: &str, full_edition: bool) -> Result<Vec<String>> {
    let prefix = if full_edition { "rtk" } else { "rtk-oss" };
    if !matches!(arch, "x86_64" | "aarch64") {
        bail!("no release is built for {arch}");
    }
    let targets: &[&str] = match os {
        "macos" => &["apple-darwin"],
        // The static musl build first, as install.sh picks it: it starts
        // whatever glibc the system has.
        "linux" => &["unknown-linux-musl", "unknown-linux-gnu"],
        _ => bail!("rtk does not update itself on {os}"),
    };
    Ok(targets
        .iter()
        .map(|target| format!("{prefix}-{arch}-{target}.tar.gz"))
        .collect())
}

/// The SHA-256 `checksums.txt` (`sha256sum` output) gives for `filename`.
fn expected_sha(checksums: &str, filename: &str) -> Option<String> {
    checksums.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let (sha, name) = (parts.next()?, parts.next()?);
        // `sha256sum` marks a file read in binary mode with `*`.
        let name = name.strip_prefix('*').unwrap_or(name);
        let is_sha = sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit());
        (parts.next().is_none() && name == filename && is_sha).then(|| sha.to_ascii_lowercase())
    })
}

/// The first candidate the release has, with its SHA-256.
fn pick_asset(checksums: &str, candidates: &[String]) -> Result<(String, String)> {
    candidates
        .iter()
        .find_map(|name| expected_sha(checksums, name).map(|sha| (name.clone(), sha)))
        .with_context(|| {
            format!(
                "the release has no archive for this platform ({})",
                candidates.join(", ")
            )
        })
}

// ── Download and unpack ───────────────────────────────────────

fn download(url: &str, limit: u64) -> Result<Vec<u8>> {
    let user_agent = format!("rtk/{}", env!("CARGO_PKG_VERSION"));
    // nosemgrep: ureq-outside-telemetry -- downloads a public release asset of rtk; sends nothing but a User-Agent
    let request = ureq::get(url).header("User-Agent", &user_agent);
    let mut response = http::global_timeout(request, DOWNLOAD_TIMEOUT)
        .call()
        .with_context(|| format!("GET {url}"))?;
    let mut bytes = Vec::new();
    response
        .body_mut()
        .with_config()
        .reader()
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading {url}"))?;
    if bytes.len() as u64 > limit {
        bail!("{url} is larger than {limit} bytes");
    }
    Ok(bytes)
}

fn sha256_hex(data: &[u8]) -> String {
    format!("{:x}", HexDisplay(&Sha256::digest(data)))
}

/// A number field of a tar header: octal digits, padded with spaces and NULs.
fn tar_number(field: &[u8]) -> Option<usize> {
    let text = std::str::from_utf8(field).ok()?;
    let digits = text.trim_matches(|c: char| c == '\0' || c == ' ');
    usize::from_str_radix(digits, 8).ok()
}

/// A text field of a tar header, up to its first NUL.
fn tar_text(field: &[u8]) -> &[u8] {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    &field[..end]
}

/// The content of the regular file `name` at the root of a tar. rtk's release
/// archives hold the binary there, next to the licenses; nothing else is read,
/// and nothing is written to disk.
fn find_in_tar<'a>(tar: &'a [u8], name: &str) -> Result<&'a [u8]> {
    let mut offset = 0usize;
    while let Some(header) = tar.get(offset..offset + TAR_BLOCK) {
        // Two empty blocks end an archive.
        if header.iter().all(|&b| b == 0) {
            break;
        }
        let size = tar_number(&header[124..136]).context("unreadable size in the archive")?;
        let start = offset + TAR_BLOCK;
        let end = start
            .checked_add(size)
            .context("impossible size in the archive")?;
        let entry = tar_text(&header[0..100]);
        let entry = entry.strip_prefix(b"./").unwrap_or(entry);
        let at_root = tar_text(&header[345..500]).is_empty();
        let regular = matches!(header[156], b'0' | 0);
        if regular && at_root && entry == name.as_bytes() {
            return tar.get(start..end).context("the archive is cut short");
        }
        offset = start
            .checked_add(size.div_ceil(TAR_BLOCK) * TAR_BLOCK)
            .context("impossible size in the archive")?;
    }
    bail!("no `{name}` in the archive")
}

fn extract_binary(archive: &[u8]) -> Result<Vec<u8>> {
    let mut tar = Vec::new();
    flate2::read::GzDecoder::new(archive)
        .take(MAX_UNPACKED_BYTES + 1)
        .read_to_end(&mut tar)
        .context("the archive is not a gzip file")?;
    if tar.len() as u64 > MAX_UNPACKED_BYTES {
        bail!("the archive unpacks to more than {MAX_UNPACKED_BYTES} bytes");
    }
    find_in_tar(&tar, BINARY_NAME).map(<[u8]>::to_vec)
}

// ── Install ───────────────────────────────────────────────────

/// `exe` with `suffix` added to its file name: `rtk` → `rtk.new`.
fn sibling(exe: &Path, suffix: &str) -> PathBuf {
    let mut name = exe.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    exe.with_file_name(name)
}

/// Writes the new binary at `path`, executable. Whatever is at that name is
/// removed first and the file is created new, so a link left there, by a past
/// update that died or by someone else, is replaced and never written through.
fn write_new_binary(path: &Path, content: &[u8]) -> Result<()> {
    if std::fs::symlink_metadata(path).is_ok() {
        std::fs::remove_file(path)
            .with_context(|| format!("cannot remove the stale {}", path.display()))?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o755);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("cannot create {}", path.display()))?;
    std::io::Write::write_all(&mut file, content)
        .with_context(|| format!("cannot write {}", path.display()))
}

/// Runs the new binary once and checks it reports `version`. A download can be
/// intact and still not start here: built for another libc, or for a newer
/// system than this one.
fn verify_new_binary(path: &Path, version: &str) -> Result<()> {
    // nosemgrep: dynamic-command-execution — the binary just downloaded and checked against the release's SHA-256, run once with the fixed `--version` argument
    let output = std::process::Command::new(path)
        .arg("--version")
        // Its own release check and ping have no business running in a trial.
        .env("RTK_NO_UPDATE_CHECK", "1")
        .env("RTK_TELEMETRY_DISABLED", "1")
        .stdin(std::process::Stdio::null())
        .output()
        .with_context(|| format!("the downloaded binary does not start ({})", path.display()))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let reported = stdout.split_whitespace().nth(1).unwrap_or_default();
    if !output.status.success() || reported != version {
        bail!(
            "the downloaded binary did not report version {version} (it printed {:?})",
            stdout.trim()
        );
    }
    Ok(())
}

/// Renames `new` over `exe`, keeping the old binary at `backup` until that
/// worked. When it did not, the old binary is put back, and the error says
/// whether that worked too.
fn swap_into_place(new: &Path, exe: &Path, backup: &Path) -> Result<()> {
    if std::fs::symlink_metadata(backup).is_ok() {
        std::fs::remove_file(backup)
            .with_context(|| format!("cannot remove the stale {}", backup.display()))?;
    }
    std::fs::rename(exe, backup).with_context(|| format!("cannot move {}", exe.display()))?;
    if let Err(swap) = std::fs::rename(new, exe) {
        return Err(match std::fs::rename(backup, exe) {
            Ok(()) => anyhow::Error::new(swap)
                .context("cannot install the new binary; the previous one is back in place"),
            Err(rollback) => anyhow::Error::new(swap).context(format!(
                "cannot install the new binary, and cannot put the previous one back ({rollback}): restore {} from {} by hand",
                exe.display(),
                backup.display()
            )),
        });
    }
    let _ = std::fs::remove_file(backup);
    Ok(())
}

/// Held while a release is installed, so two updates never swap the binary at
/// once (`rtk update` typed while the automatic install runs).
struct InstallLock(PathBuf);

impl InstallLock {
    /// `None` when another update holds it.
    fn acquire(path: PathBuf) -> Result<Option<Self>> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        for _ in 0..2 {
            let created = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path);
            match created {
                Ok(_) => return Ok(Some(Self(path))),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    if !is_stale(&path) {
                        return Ok(None);
                    }
                    let _ = std::fs::remove_file(&path);
                }
                Err(e) => {
                    return Err(e).with_context(|| format!("cannot create {}", path.display()));
                }
            }
        }
        Ok(None)
    }
}

impl Drop for InstallLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn is_stale(lock: &Path) -> bool {
    std::fs::metadata(lock)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age.as_secs() >= STALE_LOCK_SECS)
}

/// Downloads the release `tag`, checks it, and puts it in the place of `exe`.
/// `progress` gets one line per step; the automatic install passes a sink.
/// On any error `exe` is the binary it was.
pub fn install_release(tag: &str, exe: &Path, progress: &mut dyn FnMut(&str)) -> Result<()> {
    if !is_plain_tag(tag) {
        bail!("unexpected release tag {tag:?}");
    }
    let version = tag.strip_prefix('v').unwrap_or(tag);
    let dir = exe
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .with_context(|| format!("{} has no directory", exe.display()))?;
    let candidates = asset_candidates(
        std::env::consts::OS,
        std::env::consts::ARCH,
        cfg!(feature = "engine"),
    )?;

    let lock_path = user_dirs::data()
        .context("rtk has no data directory to hold the update lock")?
        .join(LOCK_FILE);
    let Some(_lock) = InstallLock::acquire(lock_path)? else {
        bail!("another rtk update is running");
    };

    // Before anything is downloaded: a binary root installed is not replaced
    // by a user's rtk, and there is no point fetching it to find that out.
    tempfile::NamedTempFile::new_in(dir).with_context(|| {
        format!(
            "cannot write to {}: rtk cannot replace itself there",
            dir.display()
        )
    })?;

    progress(&format!("Reading {CHECKSUMS_FILE} of {tag}..."));
    let checksums = download(
        &format!("{DOWNLOAD_BASE}/{tag}/{CHECKSUMS_FILE}"),
        MAX_CHECKSUMS_BYTES,
    )?;
    let checksums = String::from_utf8(checksums).context("checksums.txt is not text")?;
    let (asset, expected) = pick_asset(&checksums, &candidates)?;

    progress(&format!("Downloading {asset}..."));
    let archive = download(&format!("{DOWNLOAD_BASE}/{tag}/{asset}"), MAX_ARCHIVE_BYTES)?;
    let actual = sha256_hex(&archive);
    if actual != expected {
        bail!("SHA-256 of {asset} is {actual}, checksums.txt says {expected}: not installed");
    }
    progress(&format!("SHA-256 matches ({actual})."));

    let binary = extract_binary(&archive)?;
    let new = sibling(exe, ".new");
    write_new_binary(&new, &binary)?;
    if let Err(e) = verify_new_binary(&new, version) {
        let _ = std::fs::remove_file(&new);
        return Err(e);
    }
    progress(&format!("Installing to {}...", exe.display()));
    let swapped = swap_into_place(&new, exe, &sibling(exe, ".old"));
    if swapped.is_err() {
        let _ = std::fs::remove_file(&new);
    }
    swapped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_path_tells_who_owns_the_binary() {
        assert_eq!(
            install_kind("/opt/homebrew/Cellar/rtk/1.4.0/bin/rtk"),
            InstallKind::Homebrew
        );
        assert_eq!(
            install_kind(
                r"C:\Users\me\AppData\Local\Microsoft\WinGet\Packages\rtk-ai.rtk_x\rtk.exe"
            ),
            InstallKind::Winget
        );
        assert_eq!(
            install_kind("/home/me/.cargo/bin/rtk"),
            InstallKind::SourceBuild
        );
        assert_eq!(
            install_kind("/home/me/rtk/target/release/rtk"),
            InstallKind::SourceBuild
        );
        assert_eq!(
            install_kind("/nix/store/abc-rtk/bin/rtk"),
            InstallKind::SourceBuild
        );
        assert_eq!(install_kind("/usr/bin/rtk"), InstallKind::SystemPackage);
        assert_eq!(
            install_kind("/home/me/.local/bin/rtk"),
            InstallKind::Standalone
        );
        assert_eq!(install_kind("/usr/local/bin/rtk"), InstallKind::Standalone);
    }

    #[test]
    fn only_a_standalone_binary_off_windows_is_replaced() {
        assert_eq!(refusal(InstallKind::Standalone, false), None);
        assert!(refusal(InstallKind::Standalone, true).is_some());
        for kind in [
            InstallKind::Homebrew,
            InstallKind::Winget,
            InstallKind::SourceBuild,
            InstallKind::SystemPackage,
        ] {
            assert!(refusal(kind, false).is_some(), "{kind:?}");
        }
    }

    #[test]
    fn a_tag_must_be_plain_to_go_into_an_address() {
        assert!(is_plain_tag("v1.4.0"));
        assert!(is_plain_tag("v1.4.0-rc.1"));
        assert!(!is_plain_tag(""));
        assert!(!is_plain_tag("v1.4.0/../../evil"));
        assert!(!is_plain_tag("v1.4.0?x=1"));
        assert!(!is_plain_tag("v1.4.0 "));
        assert!(!is_plain_tag(&"1".repeat(65)));
    }

    #[test]
    fn the_archive_follows_the_platform_and_the_edition() {
        assert_eq!(
            asset_candidates("macos", "aarch64", true).expect("macos"),
            ["rtk-aarch64-apple-darwin.tar.gz"]
        );
        assert_eq!(
            asset_candidates("macos", "x86_64", false).expect("macos oss"),
            ["rtk-oss-x86_64-apple-darwin.tar.gz"]
        );
        assert_eq!(
            asset_candidates("linux", "aarch64", true).expect("linux"),
            [
                "rtk-aarch64-unknown-linux-musl.tar.gz",
                "rtk-aarch64-unknown-linux-gnu.tar.gz"
            ]
        );
        assert!(asset_candidates("windows", "x86_64", true).is_err());
        assert!(asset_candidates("linux", "riscv64", true).is_err());
    }

    const SHA_A: &str = "fc29c0490326f1a165283f5cab5a33f41849f13f1b1aec9f163dcab4715c7044";
    const SHA_B: &str = "cc57c1abe7d087bbcc161143d77551f1040ca07012d94d934d13f9db4f5c09f6";

    #[test]
    fn the_checksum_is_the_one_listed_for_that_exact_file() {
        let checksums = format!(
            "{SHA_A}  rtk-aarch64-apple-darwin.tar.gz\n\
             {SHA_B} *rtk-aarch64-unknown-linux-gnu.tar.gz\n\
             nothex  rtk-x86_64-apple-darwin.tar.gz\n"
        );
        assert_eq!(
            expected_sha(&checksums, "rtk-aarch64-apple-darwin.tar.gz").as_deref(),
            Some(SHA_A)
        );
        assert_eq!(
            expected_sha(&checksums, "rtk-aarch64-unknown-linux-gnu.tar.gz").as_deref(),
            Some(SHA_B)
        );
        // A longer name ending the same way is another file.
        assert_eq!(expected_sha(&checksums, "apple-darwin.tar.gz"), None);
        assert_eq!(
            expected_sha(&checksums, "rtk-x86_64-apple-darwin.tar.gz"),
            None
        );
    }

    #[test]
    fn the_first_archive_the_release_has_is_picked() {
        let checksums = format!("{SHA_B}  rtk-aarch64-unknown-linux-gnu.tar.gz\n");
        let candidates = asset_candidates("linux", "aarch64", true).expect("linux");
        let (asset, sha) = pick_asset(&checksums, &candidates).expect("gnu fallback");
        assert_eq!(asset, "rtk-aarch64-unknown-linux-gnu.tar.gz");
        assert_eq!(sha, SHA_B);
        assert!(pick_asset("", &candidates).is_err());
    }

    /// A tar entry as `tar` writes it: a header block, then the content padded
    /// to a whole block.
    fn tar_entry(name: &str, kind: u8, content: &[u8]) -> Vec<u8> {
        let mut header = [0u8; TAR_BLOCK];
        header[..name.len()].copy_from_slice(name.as_bytes());
        let size = format!("{:011o}\0", content.len());
        header[124..136].copy_from_slice(size.as_bytes());
        header[156] = kind;
        let mut entry = header.to_vec();
        entry.extend_from_slice(content);
        entry.resize(TAR_BLOCK + content.len().div_ceil(TAR_BLOCK) * TAR_BLOCK, 0);
        entry
    }

    fn tar_of(entries: &[Vec<u8>]) -> Vec<u8> {
        let mut tar = entries.concat();
        tar.extend_from_slice(&[0u8; 2 * TAR_BLOCK]);
        tar
    }

    #[test]
    fn the_binary_is_found_among_the_other_files() {
        let tar = tar_of(&[
            tar_entry("LICENSE", b'0', &[b'l'; 700]),
            tar_entry("./rtk", b'0', b"binary bytes"),
            tar_entry("LICENSE-ENGINE", b'0', b"text"),
        ]);
        assert_eq!(find_in_tar(&tar, "rtk").expect("rtk"), b"binary bytes");
    }

    #[test]
    fn a_directory_or_another_name_is_not_the_binary() {
        let tar = tar_of(&[
            tar_entry("rtk", b'5', b""),
            tar_entry("rtk-proxy", b'0', b"other"),
            tar_entry("bin/rtk", b'0', b"nested"),
        ]);
        assert!(find_in_tar(&tar, "rtk").is_err());
        assert!(find_in_tar(&[], "rtk").is_err());
    }

    #[test]
    fn a_cut_or_garbled_archive_is_an_error_not_a_panic() {
        let whole = tar_of(&[tar_entry("rtk", b'0', &[b'x'; 2000])]);
        assert!(find_in_tar(&whole[..TAR_BLOCK + 100], "rtk").is_err());

        let mut garbled = tar_entry("rtk", b'0', b"x");
        garbled[124..136].copy_from_slice(b"not a number");
        assert!(find_in_tar(&garbled, "rtk").is_err());

        assert!(extract_binary(b"not gzip").is_err());
    }

    #[test]
    fn a_gzipped_archive_gives_the_binary_back() {
        use std::io::Write;
        let tar = tar_of(&[tar_entry("rtk", b'0', b"binary bytes")]);
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&tar).expect("gzip");
        let archive = gz.finish().expect("gzip");
        assert_eq!(extract_binary(&archive).expect("rtk"), b"binary bytes");
    }

    #[test]
    fn sha256_is_lowercase_hex() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn the_new_binary_replaces_the_old_one_and_leaves_nothing_behind() {
        let dir = tempfile::tempdir().expect("tempdir");
        let exe = dir.path().join("rtk");
        std::fs::write(&exe, "old").expect("old");
        let (new, backup) = (sibling(&exe, ".new"), sibling(&exe, ".old"));
        assert_eq!(new, dir.path().join("rtk.new"));

        write_new_binary(&new, b"new").expect("write");
        swap_into_place(&new, &exe, &backup).expect("swap");

        assert_eq!(std::fs::read_to_string(&exe).expect("read"), "new");
        assert!(!new.exists() && !backup.exists());
    }

    #[test]
    fn a_failed_swap_puts_the_old_binary_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let exe = dir.path().join("rtk");
        std::fs::write(&exe, "old").expect("old");

        // Nothing at the new path: the rename over `exe` fails.
        let swapped = swap_into_place(&sibling(&exe, ".new"), &exe, &sibling(&exe, ".old"));

        assert!(swapped.is_err());
        assert_eq!(std::fs::read_to_string(&exe).expect("read"), "old");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_left_at_the_new_path_is_replaced_not_written_through() {
        let dir = tempfile::tempdir().expect("tempdir");
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "untouched").expect("victim");
        let new = dir.path().join("rtk.new");
        std::os::unix::fs::symlink(&victim, &new).expect("symlink");

        write_new_binary(&new, b"new").expect("write");

        assert_eq!(std::fs::read_to_string(&victim).expect("read"), "untouched");
        assert_eq!(std::fs::read(&new).expect("read"), b"new");
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&new).expect("meta").permissions().mode();
        assert_eq!(mode & 0o111, 0o111, "the new binary must be executable");
    }

    /// A stand-in for a downloaded binary: a script that prints `output`.
    #[cfg(unix)]
    fn fake_binary(dir: &Path, output: &str, exit: i32) -> PathBuf {
        let path = dir.join("rtk.new");
        let script = format!("#!/bin/sh\necho '{output}'\nexit {exit}\n");
        write_new_binary(&path, script.as_bytes()).expect("write");
        path
    }

    /// [`verify_new_binary`], tried again while the script is "busy": on Linux
    /// a test thread forking at that moment holds the just-written file open
    /// for a few milliseconds, and running it fails with ETXTBSY.
    #[cfg(unix)]
    fn trial(path: &Path, version: &str) -> Result<()> {
        let busy = |e: &anyhow::Error| {
            e.chain().any(|cause| {
                cause
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::ExecutableFileBusy)
            })
        };
        for _ in 0..100 {
            match verify_new_binary(path, version) {
                Err(e) if busy(&e) => std::thread::sleep(Duration::from_millis(20)),
                outcome => return outcome,
            }
        }
        verify_new_binary(path, version)
    }

    #[cfg(unix)]
    #[test]
    fn a_new_binary_passes_its_trial_only_by_reporting_the_release() {
        let dir = tempfile::tempdir().expect("tempdir");
        let good = fake_binary(dir.path(), "rtk 1.4.0", 0);
        assert!(trial(&good, "1.4.0").is_ok());
        // Another version than the one asked for, or a failing exit.
        assert!(trial(&good, "1.5.0").is_err());
        let failing = fake_binary(dir.path(), "rtk 1.4.0", 3);
        assert!(trial(&failing, "1.4.0").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_new_binary_that_does_not_start_fails_its_trial() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rtk.new");
        // Executable, and nothing this machine can run.
        write_new_binary(&path, &[0u8; 64]).expect("write");
        assert!(trial(&path, "1.4.0").is_err());
    }

    #[test]
    fn one_update_at_a_time_holds_the_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rtk").join(LOCK_FILE);

        let first = InstallLock::acquire(path.clone()).expect("first");
        assert!(first.is_some());
        assert!(
            InstallLock::acquire(path.clone())
                .expect("second")
                .is_none()
        );

        drop(first);
        assert!(InstallLock::acquire(path).expect("third").is_some());
    }

    #[test]
    fn a_tag_that_is_not_plain_installs_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let exe = dir.path().join("rtk");
        std::fs::write(&exe, "old").expect("old");

        let result = install_release("v1.0.0/../x", &exe, &mut |_| {});

        assert!(result.is_err());
        assert_eq!(std::fs::read_to_string(&exe).expect("read"), "old");
    }
}
