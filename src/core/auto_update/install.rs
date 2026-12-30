//! Replaces the rtk binary with a verified release, keeping the previous one.
//!
//! The archive is unpacked next to the binary so the final step is one rename
//! on the same filesystem: a running rtk keeps the file it started from and the
//! next one starts the new release. Nothing is replaced unless the archive
//! matches the signed checksum, the unpacked binary reports the expected
//! version and the binary in place is still the one the check started from; a
//! binary that does not answer after the swap is put back.

use super::feed::Version;
use crate::core::{http, process};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::time::Duration;

const MAX_ARCHIVE: u64 = 256 * 1024 * 1024;
const VERSION_TIMEOUT: Duration = Duration::from_secs(30);
const WORK_PREFIX: &str = ".rtk-update-";
const BIN: &str = "rtk";

pub struct Release<'a> {
    pub base: &'a str,
    pub version: Version,
    pub replaces: Version,
    pub asset: &'a str,
    pub sha256: &'a str,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Installed,
    NoLongerWanted,
    AnotherVersionInPlace,
}

pub fn install(
    binary: &Path,
    release: &Release,
    keep: &Path,
    still_wanted: impl FnOnce() -> Result<Option<std::fs::File>>,
) -> Result<Outcome> {
    let dir = binary.parent().context("the rtk binary has no folder")?;
    let work = fresh_work_dir(dir)?;
    let outcome = stage_and_swap(binary, release, keep, &work, still_wanted);
    let _ = std::fs::remove_dir_all(&work);
    outcome
}

pub fn rollback(binary: &Path, keep: &Path) -> Result<Version> {
    let version = version_of(keep).context("the kept previous rtk does not run")?;
    let dir = binary.parent().context("the rtk binary has no folder")?;
    let work = fresh_work_dir(dir)?;
    let outcome = put_back(keep, binary, &work).and_then(|()| {
        (version_of(binary) == Some(version))
            .then_some(version)
            .context("the restored rtk does not report its version")
    });
    let _ = std::fs::remove_dir_all(&work);
    outcome
}

pub fn version_of(binary: &Path) -> Option<Version> {
    let mut command = crate::core::utils::resolved_command(&binary.to_string_lossy());
    command
        .arg("--version")
        .env(super::DISABLE_ENV, "1")
        .env(super::available::DISABLE_CHECK_ENV, "1")
        .env("RTK_TELEMETRY_DISABLED", "1");
    let line = crate::core::utils::first_line_within(command, VERSION_TIMEOUT)?;
    let mut words = line.split_whitespace();
    (words.next()? == BIN)
        .then(|| words.next())
        .flatten()
        .and_then(Version::parse)
}

fn fresh_work_dir(dir: &Path) -> Result<PathBuf> {
    clear_leftovers(dir);
    let work = dir.join(format!("{WORK_PREFIX}{}", std::process::id()));
    std::fs::create_dir(&work).with_context(|| format!("create {}", work.display()))?;
    Ok(work)
}

fn clear_leftovers(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let ours = name
            .to_str()
            .and_then(|name| name.strip_prefix(WORK_PREFIX))
            .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()));
        if ours && entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn stage_and_swap(
    binary: &Path,
    release: &Release,
    keep: &Path,
    work: &Path,
    still_wanted: impl FnOnce() -> Result<Option<std::fs::File>>,
) -> Result<Outcome> {
    let staged = stage(release, work)?;
    let Some(choice_lock) = still_wanted()? else {
        return Ok(Outcome::NoLongerWanted);
    };
    if version_of(binary) != Some(release.replaces) {
        return Ok(Outcome::AnotherVersionInPlace);
    }
    if let Some(parent) = keep.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    keep_copy(binary, keep).with_context(|| format!("keep a copy in {}", keep.display()))?;
    std::fs::rename(&staged, binary).with_context(|| format!("replace {}", binary.display()))?;
    drop(choice_lock);
    if version_of(binary) == Some(release.version) {
        return Ok(Outcome::Installed);
    }
    put_back(keep, binary, work)?;
    anyhow::bail!(
        "rtk {} did not start after the update; the previous rtk was put back",
        release.version
    )
}

fn keep_copy(binary: &Path, keep: &Path) -> std::io::Result<()> {
    let partial = keep.with_extension("partial");
    let kept = std::fs::copy(binary, &partial).and_then(|_| std::fs::rename(&partial, keep));
    if kept.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    kept
}

fn stage(release: &Release, work: &Path) -> Result<PathBuf> {
    let url = format!(
        "{}/v{}/{}",
        release.base.trim_end_matches('/'),
        release.version,
        release.asset
    );
    let archive = work.join(release.asset);
    let response = http::get_release_asset(&url)?;
    let actual = process::save_response(response, &url, &archive, MAX_ARCHIVE)?;
    if !actual.eq_ignore_ascii_case(release.sha256) {
        anyhow::bail!(
            "{} does not match the signed checksum; nothing was changed",
            release.asset
        );
    }
    let status = crate::core::utils::resolved_command("tar")
        .env_remove("TAR_OPTIONS")
        .arg("--no-same-owner")
        .arg("-xzf")
        .arg(&archive)
        .arg("-C")
        .arg(work)
        .stdin(std::process::Stdio::null())
        .status()
        .context("run tar to unpack the update")?;
    if !status.success() {
        anyhow::bail!("could not unpack {}", release.asset);
    }
    let staged = work.join(BIN);
    if !std::fs::symlink_metadata(&staged).is_ok_and(|entry| entry.is_file()) {
        anyhow::bail!("{} holds no {BIN} binary", release.asset);
    }
    process::make_executable(&staged)?;
    match version_of(&staged) {
        Some(found) if found == release.version => Ok(staged),
        Some(found) => anyhow::bail!(
            "the downloaded rtk reports version {found}, not {}; nothing was changed",
            release.version
        ),
        None => {
            anyhow::bail!("the downloaded rtk does not run on this computer; nothing was changed")
        }
    }
}

fn put_back(keep: &Path, binary: &Path, work: &Path) -> Result<()> {
    let restore = work.join(format!("{BIN}.restore"));
    std::fs::copy(keep, &restore).with_context(|| format!("copy {}", keep.display()))?;
    process::make_executable(&restore)?;
    std::fs::rename(&restore, binary).with_context(|| format!("restore {}", binary.display()))
}

#[cfg(all(test, unix))]
pub(crate) mod testrelease {
    use std::path::Path;

    pub fn fake_rtk(path: &Path, version: &str) {
        std::fs::write(path, format!("#!/bin/sh\necho \"rtk {version}\"\n")).expect("write");
        crate::core::process::make_executable(path).expect("executable");
    }

    pub fn archive(dir: &Path, version: &str) -> Vec<u8> {
        let root = dir.join(format!("archive-{version}"));
        std::fs::create_dir_all(&root).expect("root");
        fake_rtk(&root.join("rtk"), version);
        let out = dir.join(format!("rtk-{version}.tar.gz"));
        let status = crate::core::utils::resolved_command("tar")
            .arg("-czf")
            .arg(&out)
            .arg("-C")
            .arg(&root)
            .arg("rtk")
            .status()
            .expect("tar");
        assert!(status.success());
        std::fs::read(out).expect("archive")
    }

    pub fn sha(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::testrelease::*;
    use super::*;
    use std::collections::HashMap;

    const ASSET: &str = "rtk-test.tar.gz";

    struct Lab {
        _dir: tempfile::TempDir,
        binary: PathBuf,
        keep: PathBuf,
        base: String,
        sha: String,
    }

    fn lab(served_version: &str) -> Lab {
        let dir = crate::core::test_isolation::tempdir();
        let bin_dir = dir.path().join("bin");
        std::fs::create_dir_all(&bin_dir).expect("bin dir");
        let binary = bin_dir.join("rtk");
        fake_rtk(&binary, "1.3.0");
        let bytes = archive(dir.path(), served_version);
        let sha = sha(&bytes);
        let base = crate::core::http::test_server::serve_files(HashMap::from([(
            format!("/v1.4.0/{ASSET}"),
            bytes,
        )]));
        Lab {
            keep: dir.path().join("data").join("rtk.previous"),
            _dir: dir,
            binary,
            base,
            sha,
        }
    }

    fn release<'a>(lab: &'a Lab, sha256: &'a str) -> Release<'a> {
        Release {
            base: &lab.base,
            version: Version::parse("1.4.0").expect("version"),
            replaces: Version::parse("1.3.0").expect("version"),
            asset: ASSET,
            sha256,
        }
    }

    fn wanted() -> Result<Option<std::fs::File>> {
        Ok(Some(tempfile::tempfile().expect("lock")))
    }

    fn leftovers(binary: &Path) -> Vec<String> {
        std::fs::read_dir(binary.parent().expect("dir"))
            .expect("read")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name != "rtk")
            .collect()
    }

    #[test]
    fn a_verified_release_replaces_the_binary_and_keeps_the_previous_one() {
        let lab = lab("1.4.0");
        install(&lab.binary, &release(&lab, &lab.sha), &lab.keep, wanted).expect("installed");
        assert_eq!(
            version_of(&lab.binary).map(|v| v.to_string()).as_deref(),
            Some("1.4.0")
        );
        assert_eq!(
            version_of(&lab.keep).map(|v| v.to_string()).as_deref(),
            Some("1.3.0")
        );
        assert!(leftovers(&lab.binary).is_empty());
    }

    #[test]
    fn a_folder_left_by_a_killed_update_is_cleared_and_nothing_else() {
        let lab = lab("1.4.0");
        let bin_dir = lab.binary.parent().expect("dir");
        for name in [".rtk-update-123", ".rtk-update-notes"] {
            std::fs::create_dir(bin_dir.join(name)).expect("dir");
        }
        install(&lab.binary, &release(&lab, &lab.sha), &lab.keep, wanted).expect("installed");
        assert_eq!(leftovers(&lab.binary), vec![".rtk-update-notes"]);
    }

    #[test]
    fn an_archive_that_does_not_match_the_signed_checksum_changes_nothing() {
        let lab = lab("1.4.0");
        let wrong = "0".repeat(64);
        let err =
            install(&lab.binary, &release(&lab, &wrong), &lab.keep, wanted).expect_err("refused");
        assert!(
            err.to_string()
                .contains("does not match the signed checksum")
        );
        assert_eq!(
            version_of(&lab.binary).map(|v| v.to_string()).as_deref(),
            Some("1.3.0")
        );
        assert!(!lab.keep.exists());
        assert!(leftovers(&lab.binary).is_empty());
    }

    #[test]
    fn an_archive_whose_rtk_is_a_link_changes_nothing() {
        let dir = crate::core::test_isolation::tempdir();
        let target = dir.path().join("elsewhere");
        fake_rtk(&target, "1.4.0");
        let root = dir.path().join("archive-1.4.0");
        std::fs::create_dir_all(&root).expect("root");
        std::os::unix::fs::symlink(&target, root.join("rtk")).expect("link");
        let out = dir.path().join("linked.tar.gz");
        let status = crate::core::utils::resolved_command("tar")
            .arg("-czf")
            .arg(&out)
            .arg("-C")
            .arg(&root)
            .arg("rtk")
            .status()
            .expect("tar");
        assert!(status.success());
        let bytes = std::fs::read(out).expect("archive");
        let sha = sha(&bytes);
        let binary = dir.path().join("rtk");
        fake_rtk(&binary, "1.3.0");
        let base = crate::core::http::test_server::serve_files(HashMap::from([(
            format!("/v1.4.0/{ASSET}"),
            bytes,
        )]));
        let release = Release {
            base: &base,
            version: Version::parse("1.4.0").expect("version"),
            replaces: Version::parse("1.3.0").expect("version"),
            asset: ASSET,
            sha256: &sha,
        };
        let keep = dir.path().join("rtk.previous");
        let err = install(&binary, &release, &keep, wanted).expect_err("refused");
        assert!(err.to_string().contains("holds no rtk binary"), "{err:#}");
        assert!(!keep.exists());
    }

    #[test]
    fn an_update_no_longer_wanted_once_downloaded_changes_nothing() {
        let lab = lab("1.4.0");
        let installed = install(&lab.binary, &release(&lab, &lab.sha), &lab.keep, || {
            Ok(None)
        });
        assert_eq!(installed.expect("not a failure"), Outcome::NoLongerWanted);
        assert_eq!(
            version_of(&lab.binary).map(|v| v.to_string()).as_deref(),
            Some("1.3.0")
        );
        assert!(!lab.keep.exists());
        assert!(leftovers(&lab.binary).is_empty());
    }

    #[test]
    fn a_newer_rtk_put_in_place_during_the_download_is_left_alone() {
        let lab = lab("1.4.0");
        let installed = install(&lab.binary, &release(&lab, &lab.sha), &lab.keep, || {
            fake_rtk(&lab.binary, "1.5.0");
            wanted()
        });
        assert_eq!(
            installed.expect("not a failure"),
            Outcome::AnotherVersionInPlace
        );
        assert_eq!(
            version_of(&lab.binary).map(|v| v.to_string()).as_deref(),
            Some("1.5.0")
        );
        assert!(!lab.keep.exists());
        assert!(leftovers(&lab.binary).is_empty());
    }

    #[test]
    fn a_binary_reporting_another_version_changes_nothing() {
        let lab = lab("6.6.6");
        let err =
            install(&lab.binary, &release(&lab, &lab.sha), &lab.keep, wanted).expect_err("refused");
        assert!(err.to_string().contains("reports version 6.6.6"));
        assert_eq!(
            version_of(&lab.binary).map(|v| v.to_string()).as_deref(),
            Some("1.3.0")
        );
    }

    #[test]
    fn a_missing_release_changes_nothing() {
        let lab = lab("1.4.0");
        let mut missing = release(&lab, &lab.sha);
        missing.version = Version::parse("1.5.0").expect("version");
        assert!(install(&lab.binary, &missing, &lab.keep, wanted).is_err());
        assert_eq!(
            version_of(&lab.binary).map(|v| v.to_string()).as_deref(),
            Some("1.3.0")
        );
    }

    #[test]
    fn rollback_puts_the_kept_binary_back() {
        let lab = lab("1.4.0");
        install(&lab.binary, &release(&lab, &lab.sha), &lab.keep, wanted).expect("installed");
        let restored = rollback(&lab.binary, &lab.keep).expect("rolled back");
        assert_eq!(restored.to_string(), "1.3.0");
        assert_eq!(
            version_of(&lab.binary).map(|v| v.to_string()).as_deref(),
            Some("1.3.0")
        );
        assert!(leftovers(&lab.binary).is_empty());
    }

    #[test]
    #[ignore = "downloads the published v1.3.0 rtk from GitHub"]
    fn the_published_rtk_installs_over_an_older_one() {
        let asset = &super::super::asset().expect("a published target");
        let sums = crate::core::http::get_release_asset(&format!(
            "{}/v1.3.0/checksums.txt",
            super::super::RELEASES
        ))
        .and_then(|mut r| crate::core::http::read_text_lossy(&mut r, 64 * 1024))
        .expect("checksums.txt");
        let sha256 = sums
            .lines()
            .find_map(|line| {
                let (sha, name) = line.split_once(char::is_whitespace)?;
                (name.trim().trim_start_matches('*') == asset).then(|| sha.to_string())
            })
            .expect("the asset is listed");
        let dir = crate::core::test_isolation::tempdir();
        let binary = dir.path().join("rtk");
        fake_rtk(&binary, "1.2.1");
        let keep = dir.path().join("rtk.previous");
        let release = Release {
            base: super::super::RELEASES,
            version: Version::parse("1.3.0").expect("version"),
            replaces: Version::parse("1.2.1").expect("version"),
            asset,
            sha256: &sha256,
        };
        install(&binary, &release, &keep, wanted).expect("installed");
        assert_eq!(version_of(&binary).expect("version"), release.version);
        assert_eq!(
            version_of(&keep).expect("kept"),
            Version::parse("1.2.1").expect("v")
        );
    }

    #[test]
    fn something_that_is_not_rtk_has_no_version() {
        let dir = crate::core::test_isolation::tempdir();
        let other = dir.path().join("other");
        std::fs::write(&other, "#!/bin/sh\necho \"git version 2.0.0\"\n").expect("write");
        crate::core::process::make_executable(&other).expect("executable");
        assert_eq!(version_of(&other), None);
    }
}
