//! The signed update feed and the rules that pick a release from it.
//!
//! The feed is a JSON file signed with minisign by an offline maintainer key.
//! Its public keys are compiled into release builds through
//! `RTK_UPDATE_PUBLIC_KEYS`; a build without them never updates itself. A
//! release is installed only when it is newer, within the same major version,
//! not a pre-release, listed for this computer, not rolled back before, and
//! published at least `min_age_days` ago.

use anyhow::{Context, Result};
use minisign_verify::{PublicKey, Signature};
use serde::Deserialize;
use std::collections::BTreeMap;

const PUBLIC_KEYS: Option<&str> = option_env!("RTK_UPDATE_PUBLIC_KEYS");
const SCHEMA: u32 = 1;
const DEFAULT_MIN_AGE_DAYS: u64 = 7;
const DAY_SECS: u64 = 24 * 60 * 60;

#[derive(Debug, Deserialize)]
pub struct Feed {
    pub schema: u32,
    pub serial: u64,
    #[serde(default)]
    pub min_age_days: Option<u64>,
    pub releases: Vec<Release>,
}

#[derive(Debug, Deserialize)]
pub struct Release {
    pub version: String,
    pub published_at: u64,
    pub assets: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(u64, u64, u64);

impl Version {
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.trim().trim_start_matches('v').split('.');
        let mut next = || -> Option<u64> {
            let part = parts.next()?;
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            part.parse().ok()
        };
        let version = Version(next()?, next()?, next()?);
        parts.next().is_none().then_some(version)
    }

    pub fn major(&self) -> u64 {
        self.0
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub version: Version,
    pub sha256: String,
    pub proxy_sha256: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    UpToDate,
    Wait { version: Version, ready_at: u64 },
    Install(Candidate),
}

pub struct Inputs<'a> {
    pub current: Version,
    pub asset: &'a str,
    pub proxy_asset: Option<&'a str>,
    pub last_serial: u64,
    pub skipped: &'a [String],
    pub now: u64,
}

pub fn compiled_keys() -> Vec<PublicKey> {
    parse_keys(PUBLIC_KEYS.unwrap_or_default())
}

pub fn parse_keys(text: &str) -> Vec<PublicKey> {
    text.split(|c: char| c == ',' || c.is_whitespace())
        .filter(|key| !key.is_empty())
        .filter_map(|key| PublicKey::from_base64(key).ok())
        .collect()
}

pub fn verify(feed: &[u8], signature: &str, keys: &[PublicKey]) -> Result<Feed> {
    let signature =
        Signature::decode(signature).map_err(|e| anyhow::anyhow!("unreadable signature: {e}"))?;
    if !keys
        .iter()
        .any(|key| key.verify(feed, &signature, false).is_ok())
    {
        anyhow::bail!("the update feed is not signed by an RTK release key");
    }
    let feed: Feed = serde_json::from_slice(feed).context("read the update feed")?;
    if feed.schema != SCHEMA {
        anyhow::bail!(
            "the update feed uses format {}, which this rtk does not read; update rtk by hand",
            feed.schema
        );
    }
    Ok(feed)
}

pub fn decide(feed: &Feed, ctx: &Inputs) -> Result<Decision> {
    if feed.serial < ctx.last_serial {
        anyhow::bail!(
            "the update feed is older than one already seen (serial {} < {}); ignored",
            feed.serial,
            ctx.last_serial
        );
    }
    let min_age = feed
        .min_age_days
        .unwrap_or(DEFAULT_MIN_AGE_DAYS)
        .saturating_mul(DAY_SECS);
    let mut ready: Option<Candidate> = None;
    let mut waiting: Option<(Version, u64)> = None;
    for release in &feed.releases {
        let Some(version) = eligible_version(release, ctx) else {
            continue;
        };
        let Some(sha256) = release.assets.get(ctx.asset).and_then(|s| sha256_hex(s)) else {
            continue;
        };
        let ready_at = release.published_at.saturating_add(min_age);
        if ready_at > ctx.now {
            if waiting.is_none_or(|(v, _)| version > v) {
                waiting = Some((version, ready_at));
            }
            continue;
        }
        if ready.as_ref().is_none_or(|c| version > c.version) {
            let proxy_sha256 = ctx
                .proxy_asset
                .and_then(|asset| release.assets.get(asset))
                .and_then(|s| sha256_hex(s));
            ready = Some(Candidate {
                version,
                sha256,
                proxy_sha256,
            });
        }
    }
    Ok(match (ready, waiting) {
        (Some(candidate), _) => Decision::Install(candidate),
        (None, Some((version, ready_at))) => Decision::Wait { version, ready_at },
        (None, None) => Decision::UpToDate,
    })
}

fn eligible_version(release: &Release, ctx: &Inputs) -> Option<Version> {
    let version = Version::parse(&release.version)?;
    let wanted = version > ctx.current
        && version.major() == ctx.current.major()
        && !ctx.skipped.iter().any(|s| *s == version.to_string());
    wanted.then_some(version)
}

fn sha256_hex(text: &str) -> Option<String> {
    (text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| text.to_ascii_lowercase())
}

#[cfg(test)]
pub(crate) mod testkey {
    use blake2::{Blake2b512, Digest};
    use ed25519_dalek::{Signer, SigningKey};

    pub const KEY_ID: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];

    pub fn signing_key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    pub fn public_key(seed: u8) -> String {
        let mut bytes = b"Ed".to_vec();
        bytes.extend_from_slice(&KEY_ID);
        bytes.extend_from_slice(&signing_key(seed).verifying_key().to_bytes());
        base64(&bytes)
    }

    pub fn sign(seed: u8, message: &[u8]) -> String {
        let key = signing_key(seed);
        let digest = Blake2b512::digest(message);
        let signature = key.sign(&digest).to_bytes();
        let mut line = b"ED".to_vec();
        line.extend_from_slice(&KEY_ID);
        line.extend_from_slice(&signature);
        let comment = "timestamp:0\tfile:update.json";
        let global = key
            .sign(&[&signature[..], comment.as_bytes()].concat())
            .to_bytes();
        format!(
            "untrusted comment: test\n{}\ntrusted comment: {comment}\n{}\n",
            base64(&line),
            base64(&global)
        )
    }

    fn base64(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let n = chunk
                .iter()
                .enumerate()
                .fold(0u32, |acc, (i, b)| acc | (u32::from(*b) << (16 - 8 * i)));
            for i in 0..4 {
                if i <= chunk.len() {
                    out.push(TABLE[((n >> (18 - 6 * i)) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SHA_P: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const ASSET: &str = "rtk-aarch64-apple-darwin.tar.gz";
    const PROXY: &str = "rtk-proxy-aarch64-apple-darwin.tar.gz";
    const NOW: u64 = 100 * DAY_SECS;

    fn release(version: &str, days_ago: u64) -> Release {
        Release {
            version: version.to_string(),
            published_at: NOW - days_ago * DAY_SECS,
            assets: BTreeMap::from([
                (ASSET.to_string(), SHA_A.to_string()),
                (PROXY.to_string(), SHA_P.to_string()),
            ]),
        }
    }

    fn feed(releases: Vec<Release>) -> Feed {
        Feed {
            schema: 1,
            serial: 10,
            min_age_days: None,
            releases,
        }
    }

    fn decide_from(current: &str, releases: Vec<Release>, skipped: &[String]) -> Decision {
        let ctx = Inputs {
            current: Version::parse(current).expect("version"),
            asset: ASSET,
            proxy_asset: Some(PROXY),
            last_serial: 0,
            skipped,
            now: NOW,
        };
        decide(&feed(releases), &ctx).expect("decision")
    }

    fn installs(decision: Decision) -> String {
        match decision {
            Decision::Install(candidate) => candidate.version.to_string(),
            other => panic!("expected an install, got {other:?}"),
        }
    }

    #[test]
    fn versions_parse_strictly() {
        assert_eq!(Version::parse("1.3.0"), Some(Version(1, 3, 0)));
        assert_eq!(Version::parse("v1.10.2"), Some(Version(1, 10, 2)));
        for bad in [
            "1.3",
            "1.3.0.1",
            "1.3.0-rc.1",
            "1.a.0",
            "",
            "1..0",
            "+1.0.0",
        ] {
            assert_eq!(Version::parse(bad), None, "{bad}");
        }
        assert!(Version(1, 10, 0) > Version(1, 9, 9));
    }

    #[test]
    fn the_newest_release_past_its_wait_is_installed() {
        let releases = vec![release("1.3.1", 20), release("1.4.0", 8)];
        assert_eq!(installs(decide_from("1.3.0", releases, &[])), "1.4.0");
    }

    #[test]
    fn a_release_inside_its_wait_is_not_installed_yet() {
        let releases = vec![release("1.4.0", 2)];
        assert_eq!(
            decide_from("1.3.0", releases, &[]),
            Decision::Wait {
                version: Version(1, 4, 0),
                ready_at: NOW + 5 * DAY_SECS
            }
        );
    }

    #[test]
    fn an_older_ready_release_is_installed_while_a_newer_one_waits() {
        let releases = vec![release("1.4.0", 1), release("1.3.2", 9)];
        assert_eq!(installs(decide_from("1.3.0", releases, &[])), "1.3.2");
    }

    #[test]
    fn the_feed_can_shorten_the_wait() {
        let mut short = feed(vec![release("1.4.0", 1)]);
        short.min_age_days = Some(0);
        let ctx = Inputs {
            current: Version(1, 3, 0),
            asset: ASSET,
            proxy_asset: None,
            last_serial: 0,
            skipped: &[],
            now: NOW,
        };
        assert!(matches!(decide(&short, &ctx), Ok(Decision::Install(_))));
    }

    #[test]
    fn nothing_older_equal_or_of_another_major_is_installed() {
        for version in ["1.2.9", "1.3.0", "2.0.0", "0.99.0"] {
            assert_eq!(
                decide_from("1.3.0", vec![release(version, 30)], &[]),
                Decision::UpToDate,
                "{version}"
            );
        }
    }

    #[test]
    fn pre_releases_and_rolled_back_versions_are_skipped() {
        assert_eq!(
            decide_from("1.3.0", vec![release("1.4.0-rc.1", 30)], &[]),
            Decision::UpToDate
        );
        assert_eq!(
            decide_from("1.3.0", vec![release("1.4.0", 30)], &["1.4.0".to_string()]),
            Decision::UpToDate
        );
    }

    #[test]
    fn a_release_without_this_computer_asset_is_skipped() {
        let mut other = release("1.4.0", 30);
        other.assets.remove(ASSET);
        assert_eq!(decide_from("1.3.0", vec![other], &[]), Decision::UpToDate);
    }

    #[test]
    fn a_malformed_checksum_is_never_used() {
        let mut bad = release("1.4.0", 30);
        bad.assets
            .insert(ASSET.to_string(), "not-a-hash".to_string());
        assert_eq!(decide_from("1.3.0", vec![bad], &[]), Decision::UpToDate);
    }

    #[test]
    fn the_candidate_carries_the_proxy_checksum_of_the_same_release() {
        let Decision::Install(candidate) = decide_from("1.3.0", vec![release("1.4.0", 30)], &[])
        else {
            panic!("expected an install");
        };
        assert_eq!(candidate.sha256, SHA_A);
        assert_eq!(candidate.proxy_sha256.as_deref(), Some(SHA_P));
    }

    #[test]
    fn an_older_feed_than_one_already_seen_is_refused() {
        let ctx = Inputs {
            current: Version(1, 3, 0),
            asset: ASSET,
            proxy_asset: None,
            last_serial: 11,
            skipped: &[],
            now: NOW,
        };
        let err = decide(&feed(vec![release("1.4.0", 30)]), &ctx).expect_err("replay");
        assert!(err.to_string().contains("older than one already seen"));
    }

    fn feed_bytes() -> Vec<u8> {
        br#"{"schema":1,"serial":5,"releases":[{"version":"1.4.0","published_at":1,"assets":{}}]}"#
            .to_vec()
    }

    #[test]
    fn a_feed_signed_by_a_release_key_is_read() {
        let bytes = feed_bytes();
        let keys = parse_keys(&testkey::public_key(7));
        let feed = verify(&bytes, &testkey::sign(7, &bytes), &keys).expect("verified");
        assert_eq!(feed.serial, 5);
        assert_eq!(feed.releases[0].version, "1.4.0");
    }

    #[test]
    fn a_changed_feed_or_another_key_is_refused() {
        let bytes = feed_bytes();
        let signature = testkey::sign(7, &bytes);
        let mut changed = bytes.clone();
        changed[30] ^= 1;
        let keys = parse_keys(&testkey::public_key(7));
        assert!(verify(&changed, &signature, &keys).is_err());
        let other = parse_keys(&testkey::public_key(8));
        assert!(verify(&bytes, &signature, &other).is_err());
        assert!(verify(&bytes, &signature, &[]).is_err());
    }

    #[test]
    fn a_backup_key_listed_next_to_the_main_one_also_verifies() {
        let bytes = feed_bytes();
        let keys = parse_keys(&format!(
            "{}, {}",
            testkey::public_key(8),
            testkey::public_key(7)
        ));
        assert_eq!(keys.len(), 2);
        assert!(verify(&bytes, &testkey::sign(7, &bytes), &keys).is_ok());
    }

    #[test]
    fn a_feed_format_this_rtk_does_not_know_is_refused() {
        let bytes = br#"{"schema":2,"serial":5,"releases":[]}"#.to_vec();
        let keys = parse_keys(&testkey::public_key(7));
        let err = verify(&bytes, &testkey::sign(7, &bytes), &keys).expect_err("schema");
        assert!(err.to_string().contains("format 2"));
    }

    #[test]
    fn text_that_is_not_a_key_is_ignored() {
        assert!(parse_keys("not a key").is_empty());
        assert!(parse_keys("").is_empty());
    }
}
