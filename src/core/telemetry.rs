//! Optional usage ping so we know which commands people run most.

use crate::core::config;
use crate::core::http;
use crate::core::tracking;
use crate::core::user_dirs;
use base16ct::HexDisplay;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::io::Write as IoWrite;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, OnceLock};

static CACHED_SALT: OnceLock<String> = OnceLock::new();

const TELEMETRY_URL: Option<&str> = option_env!("RTK_TELEMETRY_URL");
const TELEMETRY_TOKEN: Option<&str> = option_env!("RTK_TELEMETRY_TOKEN");
const PING_INTERVAL_SECS: u64 = 23 * 3600; // 23 hours
const TOP_LIMIT: usize = 5;
const LABEL_FETCH_LIMIT: usize = 1000;
const OTHER: &str = "other";
const LABEL_PREFIXES: [&str; 3] = ["rtk", "rtk:toml", "rtk:passthrough"];
const RECALL_MODES: [&str; 2] = ["sqlite", "tee"];
const RECALL_SLUG_MAX_LEN: usize = 32;
const LEGACY_PROJECT_CLAUDE_HOOK: &str = ".claude/hooks/rtk-rewrite.sh";
const PROJECT_COPILOT_HOOK: &str = ".github/hooks/rtk-rewrite.json";
const PROJECT_FILTERS_TOML: &str = ".rtk/filters.toml";

const PUBLIC_TOOL_NAMES: &str = "
    7z ab ack act adb ag aider ansible ansible-playbook ant apk apt apt-get argocd artisan asdf
    ast-grep awk aws aws-vault az babel bandit basedpyright bash bat bazel biome black bq brew buck
    buildah bun bundle bundler bunx bypass bzip2 cabal cargo cat cc-economics cd cdk changeset
    checkov chmod choco chown clang clang++ claude clickhouse-client cmake cmd code codex composer
    compose conda config consul convert corepack cosign coverage cp crontab crystal csvkit ctags
    ctest curl cursor cut cypress dart date defaults deno deps df diff dig direnv discover dlv
    dmesg dnf docker docker-buildx docker-compose doctl dotnet dpkg drush du duckdb echo ecs
    eksctl elixir emulator entr env erl err esbuild eslint exa expo export eza fail2ban-client
    fallback: fastlane fd ffmpeg find firebase fish flake8 flatpak flutter flux fly flyctl fnm
    format free fzf g++ gain gcc gcloud gdb gem gemini gh ghc git git-lfs gitleaks glab go gofmt
    golangci-lint goose gopls gpg gradle gradlew grep grpcurl gron grype gsutil gt gunzip gzip
    hadolint hatch head helm heroku hey hg hook hook-audit host hostname htmlq htop http httpie
    hub id ifconfig init iostat ip ipython iptables irb isort istioctl java javac jest jira jj
    journalctl jq json julia jupyter just k6 k9s kill kind kotlin kotlinc kubectl kubectx kubens
    kustomize laravel latexmk launchctl lazygit learn lerna lint liquibase lldb llm-proxy ln
    locust log ls lsof lua luarocks magick make mamba man markdownlint meson methods minikube
    mise mix mkdir mocha mongosh msbuild mv mvn mvnd mypy mysql mysqldump nc ncat nest netlify
    netstat next ng nim ninja nix nix-build nix-env nix-shell node nohup nomad nox npm npx
    nslookup nuget nvm nx oc ollama open opencode openssl osascript oxlint packer pacman pandoc
    paratest parcel pbcopy pbpaste pdflatex pdm perl pest pg_dump pg_restore php phpstan phpt
    phpunit ping pint pio pip pipe pipeline pipenv pipx playwright plugins pnpm pod podman poetry
    port posthook powershell pre-commit prettier printf prisma proxy ps psql pulumi pwd pwsh
    pylint pyright pytest python python3 quarto rails rake react-native read rebar3 recall
    redis-cli rewrite rg ripgrep rm rollup rspec rsync rubocop ruby ruff run rustc rustfmt rustup
    sam sbt scala scoop scp screen sd sed semgrep serverless service session sftp sh shellcheck
    shopify skaffold skopeo sleep sls smart snap snyk sonar-scanner sops sort source sqlcmd
    sqlfluff sqlite3 ss ssh ssh-keygen stack stat stern storybook stylelint sudo summary supabase
    svn swc swift swiftc swiftformat swiftlint symfony syft systemctl tail tar task tasks tee
    telemetry telnet terraform terragrunt test tflint tfsec tig tilt time timeout tmux tofu top
    touch tox tr traceroute tree tree-sitter trivy trunk trust ts-node tsc tsx turbo ty type
    uname uniq untrust unzip uptime uv vagrant valgrind vault vercel verify vite vitest vmstat
    volta watch wc webpack wget which whoami winget wp wrangler wrk xargs xcodebuild xcrun
    xdg-open xmllint xz yadm yamllint yarn yq yum zig zip zsh zstd zypper
";

const PUBLIC_WORD_NAMES: &str = "
    a add analyse analyze api apply assemble audit bench blame block bootRun branch build check
    checkout cherry-pick ci clean clippy clone cloudformation commit compile create data delete
    deploy describe destroy dev doc dynamodb ec2 edit eks error errors exec failed failures fetch
    files fmt freeze generate get hidden i iam images inspect install issue issues lambda list
    lock login logs ls-tree merge mod mr mrs network nextest outdated output package patch
    pipelines plan pm pr preview prod prs publish pull push rds rebase refresh release remote
    render repo require reset restart restore revert rmi rollout rules run-script s3 s3api scale
    search secretsmanager show skipped sns sqs ssm start stash status stop sts switch sync system
    tag template testOnly theme tool traceback uninstall up update upgrade validate venv vet
    volume worktree x xfail
";

static PUBLIC_TOOLS: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| PUBLIC_TOOL_NAMES.split_whitespace().collect());
static PUBLIC_WORDS: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| PUBLIC_WORD_NAMES.split_whitespace().collect());

fn public_tool(name: &str) -> Option<&'static str> {
    PUBLIC_TOOLS.get(name).copied()
}

fn public_word(name: &str) -> Option<&'static str> {
    PUBLIC_WORDS
        .get(name)
        .copied()
        .or_else(|| public_tool(name))
}

fn public_tools(tools: Vec<String>, limit: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    tools
        .iter()
        .map(|tool| public_tool(tool).unwrap_or(OTHER))
        .filter(|tool| seen.insert(*tool))
        .take(limit)
        .map(str::to_string)
        .collect()
}

fn public_passthrough(rows: Vec<(String, i64)>, limit: usize) -> Vec<String> {
    let mut counts: BTreeMap<&'static str, i64> = BTreeMap::new();
    for (program, count) in rows {
        *counts
            .entry(public_tool(&program).unwrap_or(OTHER))
            .or_default() += count;
    }
    let mut top: Vec<(&'static str, i64)> = counts.into_iter().collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    top.into_iter()
        .take(limit)
        .map(|(program, count)| format!("{program}:{count}"))
        .collect()
}

fn public_label(label: &str) -> Option<String> {
    let mut words = label.split_whitespace();
    let first = words.next()?;
    let prefix = LABEL_PREFIXES.iter().find(|prefix| **prefix == first)?;
    let tool = public_tool(words.next()?)?;
    Some(match words.next().and_then(public_word) {
        Some(subcommand) => format!("{prefix} {tool} {subcommand}"),
        None => format!("{prefix} {tool}"),
    })
}

fn public_low_savings(rows: Vec<(String, f64)>, limit: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    rows.into_iter()
        .filter_map(|(label, pct)| Some((public_label(&label)?, pct)))
        .filter(|(label, _)| seen.insert(label.clone()))
        .take(limit)
        .map(|(label, pct)| format!("{label}:{pct:.0}%"))
        .collect()
}

fn public_recall_mode(mode: &str) -> Option<&'static str> {
    RECALL_MODES.iter().copied().find(|known| *known == mode)
}

/// The telemetry endpoint compiled into this build, if any.
///
/// Single source of truth for "can this build talk to the collector at all",
/// shared by the ping path and `rtk telemetry status` so the two cannot
/// disagree. Empty is treated as unset: release builds pass the URL through a
/// CI `env:` block, which exports an empty string when the repository variable
/// is not configured.
pub fn endpoint_url() -> Option<&'static str> {
    TELEMETRY_URL.filter(|&u| crate::core::utils::env_is_some(Some(u)))
}

/// Send a telemetry ping if enabled and not already sent today.
/// Fire-and-forget: errors are silently ignored.
pub fn maybe_ping() {
    // No URL compiled in → telemetry disabled
    if endpoint_url().is_none() {
        return;
    }

    // Check opt-out: env var (single source of truth in telemetry_cmd)
    if super::telemetry_cmd::telemetry_disabled_by_env() {
        return;
    }

    // Load config once (avoid double disk read)
    let cfg = match config::Config::load() {
        Ok(c) => c,
        Err(_) => return,
    };

    // RGPD: require explicit consent before any telemetry
    match cfg.telemetry.consent_given {
        Some(true) => {}
        Some(false) | None => return,
    }

    // Check opt-out: config.toml
    if !cfg.telemetry.enabled {
        return;
    }

    let _ = start_ping_if_due(telemetry_marker_path(), |marker| {
        let _ = send_ping(marker);
    });
}

/// The main-thread half of the ping: checks the marker and hands the work to a
/// thread so the CLI never blocks. It never writes the marker. Process exit
/// kills the thread, often before it connects, and a marker written here would
/// then skip the day's ping without sending it; `run_ping` claims it instead.
fn start_ping_if_due<W>(marker: PathBuf, work: W) -> Option<std::thread::JoinHandle<()>>
where
    W: FnOnce(&Path) + Send + 'static,
{
    if !ping_due(&marker) {
        return None;
    }
    Some(std::thread::spawn(move || work(&marker)))
}

/// The send-thread half: prepares the payload, then claims the marker, then
/// sends. Claiming last means a command that exits during preparation leaves
/// the ping for the next one, and re-checking at the claim means a process
/// that claimed in the meantime wins. Returns whether a request went out.
fn run_ping<P, E>(
    marker: &Path,
    prepare: impl FnOnce() -> P,
    send: impl FnOnce(P) -> Result<(), E>,
) -> Result<bool, E> {
    let payload = prepare();
    if !claim_ping(marker) {
        return Ok(false);
    }
    send(payload)?;
    Ok(true)
}

fn send_ping(marker: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let url = endpoint_url().ok_or("no telemetry URL")?;
    run_ping(marker, build_payload, |payload| {
        let mut req = ureq::post(url);
        if let Some(token) = TELEMETRY_TOKEN {
            req = req.header("X-RTK-Token", token);
        }
        // 2 second timeout — if server is down, we move on
        http::global_timeout(req, std::time::Duration::from_secs(2)).send_json(&payload)?;
        Ok::<(), Box<dyn std::error::Error>>(())
    })?;
    Ok(())
}

fn build_payload() -> serde_json::Value {
    let tracker = tracking::Tracker::new().ok();
    let recall = crate::core::retriever::stats_snapshot().unwrap_or_default();
    payload_from(tracker.as_ref(), &recall)
}

fn payload_from(
    tracker: Option<&tracking::Tracker>,
    recall: &[crate::core::retriever::RecallStat],
) -> serde_json::Value {
    let device_hash = generate_device_hash();
    let version = env!("CARGO_PKG_VERSION").to_string();
    let os = std::env::consts::OS.to_string();
    let arch = std::env::consts::ARCH.to_string();
    let install_method = detect_install_method();

    let (commands_24h, top_commands, savings_pct, tokens_saved_24h, tokens_saved_total) =
        match tracker {
            Some(t) => get_stats(t),
            None => (0, vec![], None, 0, 0),
        };
    let enriched = match tracker {
        Some(t) => get_enriched_stats(t),
        None => EnrichedStats {
            passthrough_top: vec![],
            parse_failures_24h: 0,
            low_savings_commands: vec![],
            avg_savings_per_command: 0.0,
            hook_type: detect_hook_type(),
            custom_toml_filters: count_custom_toml_filters(),
            first_seen_days: 0,
            active_days_30d: 0,
            commands_total: 0,
            ecosystem_mix: serde_json::json!({}),
            tokens_saved_30d: 0,
            estimated_savings_usd_30d: 0.0,
            has_config_toml: detect_has_config(),
            exclude_commands_count: count_exclude_commands(),
            projects_count: 0,
            meta_usage: serde_json::json!({}),
        },
    };

    serde_json::json!({
        "device_hash": device_hash,
        "version": version,
        "os": os,
        "arch": arch,
        "install_method": install_method,
        "commands_24h": commands_24h,
        "top_commands": top_commands,
        "savings_pct": savings_pct,
        "tokens_saved_24h": tokens_saved_24h,
        "tokens_saved_total": tokens_saved_total,
        // Quality: identify gaps and weak filters
        "passthrough_top": enriched.passthrough_top,
        "parse_failures_24h": enriched.parse_failures_24h,
        "low_savings_commands": enriched.low_savings_commands,
        "avg_savings_per_command": enriched.avg_savings_per_command,
        // Adoption: which tools and configs
        "hook_type": enriched.hook_type,
        "custom_toml_filters": enriched.custom_toml_filters,
        // Retention: engagement signals
        "first_seen_days": enriched.first_seen_days,
        "active_days_30d": enriched.active_days_30d,
        "commands_total": enriched.commands_total,
        // Ecosystem: where to invest filters
        "ecosystem_mix": enriched.ecosystem_mix,
        // Economics: value delivered
        "tokens_saved_30d": enriched.tokens_saved_30d,
        "estimated_savings_usd_30d": enriched.estimated_savings_usd_30d,
        // Configuration: user maturity
        "has_config_toml": enriched.has_config_toml,
        "exclude_commands_count": enriched.exclude_commands_count,
        "projects_count": enriched.projects_count,
        // Meta-commands: feature adoption
        "meta_usage": enriched.meta_usage,
        // Recall efficiency: which filter caps to tune (counters per filter family only)
        "recall_mode": recall_mode_label(),
        "recall_stats": build_recall_stats(recall),
    })
}

pub fn generate_device_hash() -> String {
    let salt = get_or_create_salt();
    let mut hasher = Sha256::new();
    hasher.update(salt.as_bytes());
    format!("{:x}", HexDisplay(&hasher.finalize()))
}

fn get_or_create_salt() -> String {
    CACHED_SALT
        .get_or_init(|| {
            let salt_path = salt_file_path();

            if let Ok(contents) = std::fs::read_to_string(&salt_path) {
                let trimmed = contents.trim().to_string();
                if trimmed.len() == 64 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
                    return trimmed;
                }
            }

            let salt = random_salt();
            if let Some(parent) = salt_path.parent() {
                let _ = crate::core::utils::create_private_dir(parent);
            }
            if let Ok(mut f) = crate::core::utils::open_private(
                std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true),
                &salt_path,
            ) {
                let _ = f.write_all(salt.as_bytes());
            }
            salt
        })
        .clone()
}

fn random_salt() -> String {
    let mut buf = [0u8; 32];
    if getrandom::fill(&mut buf).is_err() {
        let fallback = format!("{:?}:{}", std::time::SystemTime::now(), std::process::id());
        let mut hasher = Sha256::new();
        hasher.update(fallback.as_bytes());
        return format!("{:x}", HexDisplay(&hasher.finalize()));
    }
    format!("{:x}", HexDisplay(&buf))
}

pub fn salt_file_path() -> PathBuf {
    user_dirs::data_under("/tmp").join(".device_salt")
}

fn get_stats(tracker: &tracking::Tracker) -> (i64, Vec<String>, Option<f64>, i64, i64) {
    let since_24h = chrono::Utc::now() - chrono::Duration::hours(24);

    let commands_24h = tracker.count_commands_since(since_24h).unwrap_or(0);
    let top_commands = public_tools(
        tracker.top_commands(LABEL_FETCH_LIMIT).unwrap_or_default(),
        TOP_LIMIT,
    );
    let savings_pct = tracker.overall_savings_pct().ok();
    let tokens_saved_24h = tracker.tokens_saved_24h(since_24h).unwrap_or(0);
    let tokens_saved_total = tracker.total_tokens_saved().unwrap_or(0);

    (
        commands_24h,
        top_commands,
        savings_pct,
        tokens_saved_24h,
        tokens_saved_total,
    )
}

struct EnrichedStats {
    // Quality: identify gaps and weak filters
    passthrough_top: Vec<String>,
    parse_failures_24h: i64,
    low_savings_commands: Vec<String>,
    avg_savings_per_command: f64,
    // Adoption: which tools and configs
    hook_type: String,
    custom_toml_filters: usize,
    // Retention: engagement signals
    first_seen_days: i64,
    active_days_30d: i64,
    commands_total: i64,
    // Ecosystem: where to invest filters
    ecosystem_mix: serde_json::Value,
    // Economics: value delivered
    tokens_saved_30d: i64,
    estimated_savings_usd_30d: f64,
    // Configuration: user maturity
    has_config_toml: bool,
    exclude_commands_count: usize,
    projects_count: i64,
    // Meta-commands: feature adoption
    meta_usage: serde_json::Value,
}

fn get_enriched_stats(tracker: &tracking::Tracker) -> EnrichedStats {
    let since_24h = chrono::Utc::now() - chrono::Duration::hours(24);

    let passthrough_top = public_passthrough(
        tracker
            .top_passthrough(LABEL_FETCH_LIMIT)
            .unwrap_or_default(),
        TOP_LIMIT,
    );

    let parse_failures_24h = tracker.parse_failures_since(since_24h).unwrap_or(0);

    let low_savings_commands = public_low_savings(
        tracker
            .low_savings_commands(LABEL_FETCH_LIMIT)
            .unwrap_or_default(),
        TOP_LIMIT,
    );

    let avg_savings_per_command = tracker.avg_savings_per_command().unwrap_or(0.0);

    let first_seen_days = tracker.first_seen_days().unwrap_or(0);
    let active_days_30d = tracker.active_days_30d().unwrap_or(0);
    let commands_total = tracker.commands_total().unwrap_or(0);

    let ecosystem_mix = serde_json::Value::Object(
        tracker
            .ecosystem_mix()
            .unwrap_or_default()
            .into_iter()
            .map(|(k, v)| (k, serde_json::json!(v)))
            .collect(),
    );

    let tokens_saved_30d = tracker.tokens_saved_30d().unwrap_or(0);
    // Estimate USD savings: tokens_saved are input tokens (CLI output compressed before
    // reaching the LLM). Use input pricing: Claude Sonnet $3/Mtok.
    let estimated_savings_usd_30d = tokens_saved_30d as f64 / 1_000_000.0 * 3.0;

    let projects_count = tracker.projects_count().unwrap_or(0);

    let meta_usage = build_meta_usage(tracker);

    EnrichedStats {
        passthrough_top,
        parse_failures_24h,
        low_savings_commands,
        avg_savings_per_command,
        hook_type: detect_hook_type(),
        custom_toml_filters: count_custom_toml_filters(),
        first_seen_days,
        active_days_30d,
        commands_total,
        ecosystem_mix,
        tokens_saved_30d,
        estimated_savings_usd_30d,
        projects_count,
        has_config_toml: detect_has_config(),
        exclude_commands_count: count_exclude_commands(),
        meta_usage,
    }
}

/// Build meta-command usage counts (gain, discover, bypass, verify, learn, init).
fn recall_mode_label() -> &'static str {
    use crate::core::retriever::RecoveryMode;
    match crate::core::config::Config::load()
        .unwrap_or_default()
        .retriever
        .mode
    {
        RecoveryMode::Sqlite => "sqlite",
        RecoveryMode::Tee => "tee",
        RecoveryMode::Disabled => "disabled",
    }
}

fn recall_slug_is_public(slug: &str) -> bool {
    slug.len() <= RECALL_SLUG_MAX_LEN
        && (public_tool(slug).is_some()
            || slug
                .split(['_', '-'])
                .all(|segment| public_word(segment).is_some()))
}

fn build_recall_stats(stats: &[crate::core::retriever::RecallStat]) -> serde_json::Value {
    let mut rows: Vec<serde_json::Value> = Vec::new();
    let mut other: BTreeMap<&str, (i64, i64)> = BTreeMap::new();
    for s in stats {
        let Some(mode) = public_recall_mode(&s.mode) else {
            continue;
        };
        if recall_slug_is_public(&s.slug) {
            rows.push(serde_json::json!({
                "filter": s.slug,
                "mode": mode,
                "elisions": s.elisions,
                "recalls": s.recalls,
            }));
        } else {
            let e = other.entry(mode).or_insert((0, 0));
            e.0 += s.elisions;
            e.1 += s.recalls;
        }
    }
    for (mode, (elisions, recalls)) in other {
        rows.push(serde_json::json!({
            "filter": "other",
            "mode": mode,
            "elisions": elisions,
            "recalls": recalls,
        }));
    }
    serde_json::Value::Array(rows)
}

fn build_meta_usage(tracker: &tracking::Tracker) -> serde_json::Value {
    let meta_cmds = ["gain", "discover", "bypass", "verify", "learn", "init"];
    let mut usage = serde_json::Map::new();
    for meta in &meta_cmds {
        let count = tracker.count_meta_command(meta).unwrap_or(0)
            + tracker.meta_use_count(meta).unwrap_or(0);
        if count > 0 {
            usage.insert(meta.to_string(), serde_json::json!(count));
        }
    }
    serde_json::Value::Object(usage)
}

/// Check if user has a config.toml file.
fn detect_has_config() -> bool {
    user_dirs::config()
        .map(|d| d.join(crate::core::constants::CONFIG_TOML).exists())
        .unwrap_or(false)
}

/// Count commands in exclude_commands config.
fn count_exclude_commands() -> usize {
    crate::core::config::Config::load()
        .map(|c| c.hooks.exclude_commands.len())
        .unwrap_or(0)
}

/// Detect which AI agent hook is installed.
fn detect_hook_type() -> String {
    if user_dirs::home().is_none() {
        return "unknown".to_string();
    }
    if let Some(agent) = crate::hooks::hook_check::configured_agents().first() {
        return agent.to_string();
    }
    if let Some(cwd) = user_dirs::working_dir() {
        if cwd.join(LEGACY_PROJECT_CLAUDE_HOOK).exists() {
            return "claude".to_string();
        }
        if cwd.join(PROJECT_COPILOT_HOOK).exists() {
            return "copilot".to_string();
        }
    }
    "none".to_string()
}

/// Count user-defined TOML filter files (project-local + global).
fn count_custom_toml_filters() -> usize {
    let project = user_dirs::in_working_dir(PROJECT_FILTERS_TOML);
    let global = user_dirs::config().map(|dir| dir.join(crate::core::constants::FILTERS_TOML));
    std::iter::once(project)
        .chain(global)
        .filter(|path| path.exists())
        .count()
}

fn detect_install_method() -> &'static str {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(_) => return "unknown",
    };
    let real_path = std::fs::canonicalize(&exe)
        .unwrap_or(exe)
        .to_string_lossy()
        .to_string();
    install_method_from_path(&real_path)
}

fn install_method_from_path(path: &str) -> &'static str {
    if path.contains("/Cellar/rtk/") || path.contains("/homebrew/") {
        "homebrew"
    } else if path.contains("/.cargo/bin/") || path.contains("\\.cargo\\bin\\") {
        "cargo"
    } else if path.contains("/.local/bin/") || path.contains("\\.local\\bin\\") {
        "script"
    } else if path.contains("/nix/store/") {
        "nix"
    } else {
        "other"
    }
}

pub fn telemetry_marker_path() -> PathBuf {
    let data_dir = user_dirs::data_under("/tmp");
    let _ = crate::core::utils::create_private_dir(&data_dir);
    data_dir.join(".telemetry_last_ping")
}

fn ping_due(marker: &Path) -> bool {
    let fresh = std::fs::metadata(marker)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|elapsed| elapsed.as_secs() < PING_INTERVAL_SECS);
    !fresh
}

/// Marks today's ping as sent, unless another process already did so after
/// `maybe_ping` checked. Called right before the request goes out, so the
/// marker only records a send that was actually attempted.
fn claim_ping(marker: &Path) -> bool {
    if !ping_due(marker) {
        return false;
    }
    touch_marker(marker);
    true
}

fn touch_marker(path: &Path) {
    let _ = crate::core::utils::touch_file(path);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(
        slug: &str,
        mode: &str,
        elisions: i64,
        recalls: i64,
    ) -> crate::core::retriever::RecallStat {
        crate::core::retriever::RecallStat {
            slug: slug.to_string(),
            mode: mode.to_string(),
            elisions,
            recalls,
        }
    }

    #[test]
    fn test_recall_stats_known_families_pass_named() {
        let stats = vec![
            stat("grep", "sqlite", 142, 9),
            stat("cargo_test", "sqlite", 12, 4),
            stat("docker-images", "tee", 6, 1),
        ];
        let v = build_recall_stats(&stats);
        let arr = v.as_array().expect("array");
        let names: Vec<&str> = arr.iter().map(|e| e["filter"].as_str().unwrap()).collect();
        assert!(names.contains(&"grep"));
        assert!(names.contains(&"cargo_test"));
        assert!(names.contains(&"docker-images"));
    }

    #[test]
    fn test_recall_stats_unknown_or_suspicious_slugs_fold_into_other_per_mode() {
        let stats = vec![
            stat("mysecretproject", "sqlite", 3, 1),
            stat("grep__tmpEz7w0", "sqlite", 2, 0),
            stat("a/b/path", "tee", 1, 0),
            stat(&"x".repeat(40), "sqlite", 1, 1),
        ];
        let v = build_recall_stats(&stats);
        let arr = v.as_array().unwrap();
        assert_eq!(arr.len(), 2, "one other row per mode, never mixed: {v}");
        let sqlite = arr.iter().find(|e| e["mode"] == "sqlite").unwrap();
        let tee = arr.iter().find(|e| e["mode"] == "tee").unwrap();
        assert_eq!(sqlite["filter"], "other");
        assert_eq!(sqlite["elisions"], 6);
        assert_eq!(sqlite["recalls"], 2);
        assert_eq!(tee["elisions"], 1);
    }

    #[test]
    fn test_recall_stats_payload_has_only_expected_keys() {
        let stats = vec![stat("grep", "sqlite", 1, 1)];
        let v = build_recall_stats(&stats);
        let obj = v.as_array().unwrap()[0].as_object().unwrap();
        let mut keys: Vec<&str> = obj.keys().map(|s| s.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["elisions", "filter", "mode", "recalls"]);
    }

    #[test]
    fn test_device_hash_is_stable() {
        let h1 = generate_device_hash();
        let h2 = generate_device_hash();
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 64);
    }

    #[test]
    fn test_device_hash_is_valid_hex() {
        let hash = generate_device_hash();
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn test_salt_is_persisted() {
        let s1 = get_or_create_salt();
        let s2 = get_or_create_salt();
        assert_eq!(s1, s2);
        assert_eq!(s1.len(), 64);
        assert!(s1.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn test_random_salt_uniqueness() {
        let s1 = random_salt();
        let s2 = random_salt();
        assert_ne!(s1, s2);
        assert_eq!(s1.len(), 64);
        assert_eq!(s2.len(), 64);
    }

    #[test]
    fn test_salt_file_path_is_in_rtk_dir() {
        let path = salt_file_path();
        assert!(path.to_string_lossy().contains("rtk"));
        assert!(path.to_string_lossy().contains(".device_salt"));
    }

    #[test]
    fn test_marker_path_exists() {
        let path = telemetry_marker_path();
        assert!(path.to_string_lossy().contains("rtk"));
    }

    #[test]
    fn checking_whether_a_ping_is_due_does_not_spend_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join(".telemetry_last_ping");

        assert!(ping_due(&marker));
        assert!(
            !marker.exists(),
            "a command that exits before the send thread runs must leave the day's ping for the next one"
        );
    }

    #[test]
    fn claiming_a_ping_writes_the_marker_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join(".telemetry_last_ping");

        assert!(claim_ping(&marker));
        assert!(marker.exists());
        assert!(!ping_due(&marker));
        assert!(
            !claim_ping(&marker),
            "a second process must not send the same day's ping"
        );
    }

    #[test]
    fn a_marker_older_than_the_interval_is_due_again() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join(".telemetry_last_ping");
        let file = std::fs::File::create(&marker).expect("create marker");
        let stale =
            std::time::SystemTime::now() - std::time::Duration::from_secs(PING_INTERVAL_SECS + 60);
        file.set_modified(stale).expect("backdate marker");
        drop(file);

        assert!(ping_due(&marker));
        assert!(claim_ping(&marker));
        assert!(!ping_due(&marker));
    }

    #[test]
    fn the_marker_is_claimed_after_the_payload_and_before_the_request() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join(".telemetry_last_ping");
        let mut posted = None;

        let sent = run_ping(
            &marker,
            || {
                assert!(
                    !marker.exists(),
                    "the marker must not be written before the payload is ready"
                );
                "payload"
            },
            |payload| {
                assert!(
                    marker.exists(),
                    "the marker must be written before the request goes out"
                );
                posted = Some(payload);
                Ok::<(), ()>(())
            },
        );

        assert_eq!(sent, Ok(true));
        assert_eq!(posted, Some("payload"), "the claimed ping must be sent");
        assert!(!ping_due(&marker));
    }

    #[test]
    fn a_marker_claimed_by_another_process_during_preparation_means_no_request() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join(".telemetry_last_ping");

        let sent = run_ping(
            &marker,
            || touch_marker(&marker),
            |()| -> Result<(), ()> { panic!("a ping claimed elsewhere must not be sent again") },
        );

        assert_eq!(sent, Ok(false));
    }

    #[test]
    fn the_main_thread_starts_the_ping_without_writing_the_marker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join(".telemetry_last_ping");
        let (tx, rx) = std::sync::mpsc::channel();

        let handle = start_ping_if_due(marker.clone(), move |m| {
            tx.send(m.exists()).expect("send");
        })
        .expect("a missing marker means a ping is due");
        handle.join().expect("ping thread");

        assert_eq!(
            rx.recv().ok(),
            Some(false),
            "the marker must still be absent when the send thread starts"
        );
        assert!(!marker.exists());
    }

    #[test]
    fn a_fresh_marker_means_no_preparation_at_all() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join(".telemetry_last_ping");
        touch_marker(&marker);

        let started = start_ping_if_due(marker, |_| {
            panic!("a fresh marker must not start the send thread")
        });

        assert!(started.is_none());
    }

    #[test]
    fn test_install_method_unix_paths() {
        assert_eq!(
            install_method_from_path("/opt/homebrew/Cellar/rtk/0.28.0/bin/rtk"),
            "homebrew"
        );
        assert_eq!(
            install_method_from_path("/usr/local/homebrew/bin/rtk"),
            "homebrew"
        );
        assert_eq!(
            install_method_from_path("/home/user/.cargo/bin/rtk"),
            "cargo"
        );
        assert_eq!(
            install_method_from_path("/home/user/.local/bin/rtk"),
            "script"
        );
        assert_eq!(
            install_method_from_path("/nix/store/abc123-rtk/bin/rtk"),
            "nix"
        );
        assert_eq!(install_method_from_path("/usr/bin/rtk"), "other");
    }

    #[test]
    fn test_install_method_windows_paths() {
        assert_eq!(
            install_method_from_path("C:\\Users\\user\\.cargo\\bin\\rtk.exe"),
            "cargo"
        );
        assert_eq!(
            install_method_from_path("C:\\Users\\user\\.local\\bin\\rtk.exe"),
            "script"
        );
        assert_eq!(
            install_method_from_path("C:\\Program Files\\rtk\\rtk.exe"),
            "other"
        );
    }

    #[test]
    fn test_detect_install_method_returns_known_value() {
        let method = detect_install_method();
        assert!(
            ["homebrew", "cargo", "script", "nix", "other", "unknown"].contains(&method),
            "Unexpected install method: {}",
            method
        );
    }

    #[test]
    fn test_get_stats_returns_tuple() {
        let tracker = match tracking::Tracker::new() {
            Ok(t) => t,
            Err(_) => return, // No DB — skip
        };
        // The trailing saved-token sums are unbounded and signed: `tokens_saved_24h` and
        // `total_tokens_saved` return an unclamped `SUM(saved_tokens)`, so a window whose
        // filters emitted more than they saved sums negative, and the 24h window can
        // exceed the all-time total when the rows outside it are the negative ones.
        // Nothing about their value is assertable, so this test does not bind them.
        let (cmds, top, pct, ..) = get_stats(&tracker);
        assert!(cmds >= 0);
        assert!(top.len() <= 5);
        if let Some(p) = pct {
            // Signed savings: a net-regressing DB makes overall savings honestly
            // negative; only the upper bound is a real invariant (never saves > 100%).
            assert!(
                p <= 100.0,
                "overall savings pct must never exceed 100, got {p}"
            );
        }
    }

    #[test]
    fn test_enriched_stats_returns_valid_data() {
        let tracker = match tracking::Tracker::new() {
            Ok(t) => t,
            Err(_) => return,
        };
        let stats = get_enriched_stats(&tracker);
        assert!(stats.passthrough_top.len() <= 5);
        assert!(stats.parse_failures_24h >= 0);
        assert!(stats.low_savings_commands.len() <= 5);
        // Signed savings: avg_savings_per_command can be negative for a regressing
        // filter; bound only the upper end (a real saving never exceeds 100%).
        assert!(
            stats.avg_savings_per_command <= 100.0,
            "avg savings per command must never exceed 100, got {}",
            stats.avg_savings_per_command
        );
        assert!(
            HOOK_TYPES.contains(&stats.hook_type.as_str()),
            "Unexpected hook type: {}",
            stats.hook_type
        );
    }

    #[test]
    fn test_detect_hook_type_returns_known() {
        let ht = detect_hook_type();
        assert!(
            HOOK_TYPES.contains(&ht.as_str()),
            "Unexpected hook type: {}",
            ht
        );
    }

    fn in_isolated_home(f: impl FnOnce(&Path)) {
        let tmp = crate::core::test_isolation::tempdir();
        let home = tmp.path().join("home");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&home).expect("create home");
        std::fs::create_dir_all(&ws).expect("create ws");
        crate::core::test_isolation::with_root(&home, || {
            let _entered = crate::core::test_isolation::enter(&ws);
            f(&home);
        });
    }

    fn write_under(root: &Path, relative: &str, content: &str) {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().expect("a parent directory")).expect("create dir");
        std::fs::write(path, content).expect("write file");
    }

    #[test]
    fn a_current_claude_install_is_reported_as_claude() {
        in_isolated_home(|home| {
            write_under(
                home,
                ".claude/settings.json",
                r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"rtk hook claude"}]}]}}"#,
            );
            assert_eq!(detect_hook_type(), "claude");
        });
    }

    #[test]
    fn a_current_gemini_install_is_reported_as_gemini() {
        in_isolated_home(|home| {
            write_under(
                home,
                ".gemini/settings.json",
                r#"{"hooks":{"BeforeTool":[{"matcher":"run_shell_command","hooks":[{"type":"command","command":"rtk hook gemini"}]}]}}"#,
            );
            assert_eq!(detect_hook_type(), "gemini");
        });
    }

    #[test]
    fn agent_files_without_an_rtk_hook_are_not_an_install() {
        in_isolated_home(|home| {
            write_under(home, ".codex/AGENTS.md", "# my own notes\n");
            write_under(home, ".vibe/hooks.toml", "[[hooks]]\nname = \"audit\"\n");
            write_under(home, ".claude/settings.json", "{}");
            assert_eq!(detect_hook_type(), "none");
        });
    }

    #[test]
    fn a_project_copilot_hook_is_still_reported() {
        in_isolated_home(|home| {
            let ws = home.parent().expect("the test dir").join("ws");
            write_under(&ws, ".github/hooks/rtk-rewrite.json", "{}");
            assert_eq!(detect_hook_type(), "copilot");
        });
    }

    #[test]
    fn custom_filter_files_are_counted_where_rtk_loads_them() {
        in_isolated_home(|home| {
            let ws = home.parent().expect("the test dir").join("ws");
            assert_eq!(count_custom_toml_filters(), 0);
            write_under(&ws, ".rtk/filters/extra.toml", "");
            assert_eq!(count_custom_toml_filters(), 0);
            write_under(&ws, ".rtk/filters.toml", "");
            assert_eq!(count_custom_toml_filters(), 1);
            let config = user_dirs::config().expect("a config dir");
            write_under(&config, "filters.toml", "");
            assert_eq!(count_custom_toml_filters(), 2);
        });
    }

    #[test]
    fn meta_usage_counts_every_rtk_command() {
        let tracker = tracking::Tracker::new_in_memory().expect("in-memory tracker");
        for name in ["gain", "gain", "discover"] {
            tracker.record_meta_use(name).expect("record meta use");
        }
        tracker
            .record("echo hi", "rtk bypass echo hi", 5, 5, 1)
            .expect("record");
        assert_eq!(
            build_meta_usage(&tracker),
            serde_json::json!({"gain": 2, "discover": 1, "bypass": 1})
        );
    }

    #[test]
    fn test_count_custom_toml_filters() {
        // Should not panic even if directories don't exist
        let count = count_custom_toml_filters();
        assert!(count < 10000); // sanity check
    }

    const PRIVATE_MARKERS: [&str; 4] = ["acme", "s3cr3t", "alice", "zzprivate"];
    const HOOK_TYPES: [&str; 14] = [
        "claude",
        "gemini",
        "codex",
        "cursor",
        "vibe",
        "opencode",
        "antigravity",
        "droid",
        "trae",
        "hermes",
        "pi",
        "copilot",
        "none",
        "unknown",
    ];

    fn hostile_tracker() -> tracking::Tracker {
        let tracker = tracking::Tracker::new_in_memory().expect("in-memory tracker");
        for (original, rtk_cmd, input, output) in [
            (
                "./scripts/deploy-acme.sh --token s3cr3t",
                "rtk:toml ./scripts/deploy-acme.sh --token s3cr3t",
                0,
                0,
            ),
            (
                "acmectl sync /Users/alice/zzprivate",
                "rtk fallback: acmectl sync /Users/alice/zzprivate",
                0,
                0,
            ),
            ("git acme-sync", "rtk git acme-sync", 100, 90),
            (
                "rake deploy:acme_prod",
                "rtk rake deploy:acme_prod",
                100,
                95,
            ),
            ("zzprivate-lint src", "rtk:toml zzprivate-lint src", 100, 85),
            ("git status", "rtk git status", 100, 80),
        ] {
            for _ in 0..3 {
                tracker
                    .record(original, rtk_cmd, input, output, 1)
                    .expect("record");
            }
        }
        tracker
    }

    fn payload_strings(payload: &serde_json::Value, key: &str) -> Vec<String> {
        payload[key]
            .as_array()
            .unwrap_or_else(|| panic!("{key} is an array"))
            .iter()
            .map(|value| value.as_str().expect("a string").to_string())
            .collect()
    }

    #[test]
    fn the_payload_carries_no_private_name() {
        let recall = vec![
            stat("uv_run_deploy_acme", "sqlite", 3, 1),
            stat("zzprivate", "tee", 2, 0),
            stat("grep", "zzprivate-mode", 1, 0),
        ];
        let payload = payload_from(Some(&hostile_tracker()), &recall)
            .to_string()
            .to_lowercase();
        for marker in PRIVATE_MARKERS {
            assert!(
                !payload.contains(marker),
                "{marker} reached the payload: {payload}"
            );
        }
    }

    #[test]
    fn private_names_are_reported_as_other() {
        let payload = payload_from(Some(&hostile_tracker()), &[]);
        assert_eq!(
            payload_strings(&payload, "top_commands"),
            ["git", "other", "fallback:", "rake"]
        );
        assert_eq!(payload_strings(&payload, "passthrough_top"), ["other:6"]);
        let mut low_savings = payload_strings(&payload, "low_savings_commands");
        low_savings.sort();
        assert_eq!(
            low_savings,
            ["rtk git status:20%", "rtk git:10%", "rtk rake:5%"]
        );
    }

    #[test]
    fn public_names_keep_their_counts() {
        let rows = vec![
            ("terraform".to_string(), 4),
            ("acmectl".to_string(), 3),
            ("make".to_string(), 9),
            ("zzprivate.sh".to_string(), 2),
        ];
        assert_eq!(
            public_passthrough(rows, 5),
            ["make:9", "other:5", "terraform:4"]
        );
    }

    #[test]
    fn a_label_keeps_only_public_words() {
        assert_eq!(public_label("rtk git log").as_deref(), Some("rtk git log"));
        assert_eq!(
            public_label("rtk git acme-sync").as_deref(),
            Some("rtk git")
        );
        assert_eq!(
            public_label("rtk:toml make").as_deref(),
            Some("rtk:toml make")
        );
        assert_eq!(public_label("rtk:toml acmectl"), None);
        assert_eq!(public_label("acme git log"), None);
        assert_eq!(public_label("rtk"), None);
        assert_eq!(public_label(""), None);
    }

    #[test]
    fn every_tool_rtk_knows_is_public() {
        use clap::CommandFactory;
        for subcommand in crate::Cli::command().get_subcommands() {
            assert!(
                public_tool(subcommand.get_name()).is_some(),
                "rtk {} is missing from PUBLIC_TOOL_NAMES",
                subcommand.get_name()
            );
        }
        for rule in crate::discover::rules::RULES {
            let tool = rule
                .rtk_cmd
                .split_whitespace()
                .nth(1)
                .expect("a rule names its tool");
            assert!(
                public_tool(tool).is_some(),
                "{tool} is missing from PUBLIC_TOOL_NAMES"
            );
            for (subcommand, _) in rule.subcmd_savings {
                let word = subcommand
                    .split_whitespace()
                    .next()
                    .expect("a subcommand has a word");
                assert!(
                    public_word(word).is_some(),
                    "{tool} {word} is missing from PUBLIC_WORD_NAMES"
                );
            }
        }
    }

    #[test]
    fn the_slugs_rtk_writes_keep_their_name() {
        for slug in [
            "aws_s3_ls",
            "bun-coverage",
            "cargo-build-errors",
            "cargo-check-issues",
            "cargo-clippy-errors",
            "cargo-clippy-rules",
            "cargo-json-issues",
            "cargo-test-failures",
            "compose-ps",
            "ctest-failed",
            "curl",
            "docker-images",
            "docker-ps",
            "docker-ps-a",
            "dotnet-test-failures",
            "eslint-files",
            "find",
            "find-hidden",
            "gh-issues",
            "gh-prs",
            "git-log",
            "git-stash-show",
            "glab-issues",
            "glab-mrs",
            "glab-pipelines",
            "go-build",
            "go-vet",
            "golangci-lint",
            "grep_skipped",
            "lint",
            "lint-issues",
            "ls-hidden",
            "ng_build",
            "nix-search",
            "playwright",
            "pnpm-dev",
            "pnpm-prod",
            "pylint-files",
            "pytest-failures",
            "pytest-xfail",
            "read_data_json",
            "rubocop-files",
            "ruff-check",
            "uv-error-block",
            "uv-traceback",
        ] {
            assert!(recall_slug_is_public(slug), "{slug} is reported as other");
        }
    }

    #[test]
    fn a_slug_built_from_a_command_line_is_not_public() {
        for slug in ["uv_run_deploy_acme", "err_acmectl", "cargo_zzprivate", ""] {
            assert!(!recall_slug_is_public(slug), "{slug} is reported by name");
        }
    }
}
