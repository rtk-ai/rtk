//! Optional usage ping so we know which commands people run most.

use crate::core::config;
use crate::core::http;
use crate::core::tracking;
use crate::core::user_dirs;
use base16ct::HexDisplay;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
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
const PROJECT_FILTERS_TOML: &str = ".rtk/filters.toml";

const WINDOW_DAYS: u32 = 30;
const COMMAND_STATS_LIMIT: usize = 20;
const ENGINE_STATS_LIMIT: usize = 40;
const PROXY_STATS_LIMIT: usize = 8;
const CUSTOM: &str = "custom";
const ALL: &str = "all";
const DIAGNOSTIC_CODE_LEN: usize = 4;
const ENGINE_SITES: [&str; 3] = ["hook", "shadow", "task"];
const ENGINE_METHODS: [&str; 30] = [
    "ansi",
    "toon",
    "minify-json",
    "web-md",
    "truncate",
    "grep-group",
    "base64-elide",
    "lockfile",
    "md-slim",
    "progress",
    "dedup",
    "cap",
    "strip-line-numbers",
    "ccr",
    "cache-align",
    "shape",
    "rle",
    "retire-pointer",
    "rtk-awareness",
    "terse-output",
    "route-tasks",
    "unicode",
    "ipynb-strip",
    "tree-sitter",
    "pixel",
    "classify",
    "route",
    "terse-prose",
    "compact-tools",
    "redact",
];
const ENGINE_SUBJECTS: [&str; 17] = [
    "read",
    "write",
    "edit",
    "shell",
    "search",
    "web",
    "subagent",
    "mcp",
    "tool_result",
    "tool_use",
    "assistant",
    "user",
    "system",
    "tools",
    "model",
    "cache",
    "any",
];
const BUILTIN_PIPELINES: [&str; 6] = [
    "rtk:default",
    "rtk:posthook",
    "rtk:proxy",
    "rtk:delegate-reads",
    "rtk:verbatim-diffs",
    "rtk:terse",
];
const DEFER_SCAN_LIMIT: usize = 5000;
const UNREWRITTEN_LIMIT: usize = 10;
const RTK: &str = "rtk";
const UNATTESTABLE: &str = "unattestable";
const ALREADY_RTK: &str = "already_rtk";
const WITHHELD: &str = "withheld";
const NO_REWRITE: &str = "no_rewrite";
const DEFER_REASONS: [&str; 4] = [UNATTESTABLE, ALREADY_RTK, WITHHELD, NO_REWRITE];
const RECOVERY_SOURCES: [&str; 2] = ["recall", "unknown"];
const HOOK_DECISIONS: [&str; 4] = ["allow", "ask", "deny", "defer"];
const PROXY_PROVIDERS: [&str; 3] = ["anthropic", "openai", "google"];
const MODEL_FAMILIES: [&str; 7] = [
    "opus", "sonnet", "haiku", "fable", "mythos", "gpt", "gemini",
];

const PUBLIC_TOOL_NAMES: &str = "
    7z ab ack act adb ag aider ansible ansible-playbook ant apk apt apt-get argocd artisan asdf
    ast-grep awk aws aws-vault az babel bandit basedpyright bash bat bazel biome black bq brew buck
    buildah bun bundle bundler bunx bypass bzip2 cabal cargo cat cc-economics cd cdk changeset
    checkov chmod choco chown clang clang++ claude clickhouse-client cmake cmd code codex composer
    compose conda config consul convert corepack cosign coverage cp crontab crystal csvkit ctags
    ctest curl cursor cut cypress dart date defaults deno deps df diff dig direnv discover dlv
    dmesg dnf docker docker-buildx docker-compose doctl dotnet dpkg drush du duckdb echo ecs
    eksctl elixir emulator entr env erl err esbuild eslint exa expo export eza fail2ban-client
    fastlane fd ffmpeg find firebase fish flake8 flatpak flutter flux fly flyctl fnm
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

fn fixed_name(names: &[&'static str], name: &str) -> Option<&'static str> {
    names.iter().copied().find(|known| *known == name)
}

fn public_pipeline(name: &str) -> &'static str {
    fixed_name(&BUILTIN_PIPELINES, name).unwrap_or(CUSTOM)
}

fn public_engine_name(kind: &str, name: &str) -> Option<(&'static str, String)> {
    let named = |known: Option<&'static str>| known.unwrap_or(OTHER).to_string();
    match kind {
        "method" => Some(("method", named(fixed_name(&ENGINE_METHODS, name)))),
        "pipeline" => Some(("pipeline", public_pipeline(name).to_string())),
        "pipeline-slice" => {
            let (pipeline, subject) = tracking::split_pipeline_slice(name)?;
            let subject = fixed_name(&ENGINE_SUBJECTS, subject).unwrap_or(OTHER);
            Some((
                "pipeline-slice",
                format!("{} {subject}", public_pipeline(pipeline)),
            ))
        }
        "recovery" => Some((
            "recovery",
            named(fixed_name(&RECOVERY_SOURCES, name).or_else(|| public_word(name))),
        )),
        "rule" => Some(("rule", ALL.to_string())),
        "llm-spend" => Some(("llm-spend", ALL.to_string())),
        tracking::WORKER_SPEND_KIND => Some((tracking::WORKER_SPEND_KIND, ALL.to_string())),
        "task" => Some(("task", ALL.to_string())),
        _ => None,
    }
}

type EngineKey = (&'static str, &'static str, String);

fn build_engine_stats(entries: Vec<tracking::AttributionEntry>, limit: usize) -> serde_json::Value {
    let mut rows: BTreeMap<EngineKey, Counts> = BTreeMap::new();
    for entry in entries {
        let Some(site) = fixed_name(&ENGINE_SITES, &entry.site) else {
            continue;
        };
        let Some((kind, name)) = public_engine_name(&entry.kind, &entry.name) else {
            continue;
        };
        let counts = [entry.calls, entry.tokens_in, entry.tokens_out, 1];
        add_counts(&mut rows, (site, kind, name), counts);
    }
    let mut kept = BTreeMap::new();
    for (index, ((site, kind, name), counts)) in ranked_by_calls(rows).into_iter().enumerate() {
        let name = if index < limit || name == ALL {
            name
        } else {
            OTHER.to_string()
        };
        add_counts(&mut kept, (site, kind, name), counts);
    }
    kept.into_iter()
        .map(
            |((site, kind, name), [calls, tokens_in, tokens_out, names])| {
                serde_json::json!({
                    "site": site,
                    "kind": kind,
                    "name": name,
                    "names": names,
                    "calls": calls,
                    "tokens_in": tokens_in,
                    "tokens_out": tokens_out,
                })
            },
        )
        .collect()
}

fn is_diagnostic_code(code: &str) -> bool {
    let bytes = code.as_bytes();
    bytes.len() == DIAGNOSTIC_CODE_LEN
        && matches!(bytes[0], b'E' | b'W')
        && bytes[1..].iter().all(u8::is_ascii_digit)
}

fn build_pipeline_status(status: Option<&serde_json::Value>) -> serde_json::Value {
    let Some(status) = status else {
        return serde_json::Value::Null;
    };
    let mut codes: BTreeMap<&str, i64> = BTreeMap::new();
    let diagnostics = status["diagnostics"].as_array();
    for code in diagnostics
        .into_iter()
        .flatten()
        .filter_map(|diagnostic| diagnostic["code"].as_str())
        .filter(|code| is_diagnostic_code(code))
    {
        *codes.entry(code).or_default() += 1;
    }
    serde_json::json!({
        "fell_back": status["fell_back"].as_bool().unwrap_or(false),
        "pipeline": status["pipeline"].as_str().map(public_pipeline),
        "codes": codes,
    })
}

fn build_hook_decisions(counts: Vec<(&'static str, i64)>) -> serde_json::Value {
    let mut decisions: BTreeMap<&str, i64> = HOOK_DECISIONS.iter().map(|name| (*name, 0)).collect();
    for (decision, count) in counts {
        if let Some(total) = decisions.get_mut(decision) {
            *total = total.saturating_add(count);
        }
    }
    serde_json::json!(decisions)
}

fn command_program(cmd: &str) -> Option<&str> {
    let (_, command) = crate::discover::registry::split_env_prefix(cmd);
    command
        .split_whitespace()
        .next()
        .map(|word| word.rsplit(['/', '\\']).next().unwrap_or(word))
}

fn has_builtin_rule(cmd: &str) -> bool {
    use crate::discover::registry::{Classification, classify_command, split_command_chain};
    split_command_chain(cmd)
        .into_iter()
        .any(|part| matches!(classify_command(part), Classification::Supported { .. }))
}

fn defer_reason(cmd: &str) -> &'static str {
    if crate::discover::lexer::contains_unattestable_construct(cmd) {
        UNATTESTABLE
    } else if command_program(cmd) == Some(RTK) {
        ALREADY_RTK
    } else if has_builtin_rule(cmd) {
        WITHHELD
    } else {
        NO_REWRITE
    }
}

fn defer_reasons(commands: &[String]) -> Vec<&'static str> {
    let mut known: HashMap<&str, &'static str> = HashMap::new();
    commands
        .iter()
        .map(|cmd| {
            *known
                .entry(cmd.as_str())
                .or_insert_with(|| defer_reason(cmd))
        })
        .collect()
}

fn build_hook_defers(reasons: &[&'static str]) -> serde_json::Value {
    let mut counts: BTreeMap<&str, i64> = DEFER_REASONS.iter().map(|name| (*name, 0)).collect();
    for reason in reasons {
        *counts.entry(reason).or_default() += 1;
    }
    serde_json::json!(counts)
}

fn unrewritten_programs(commands: &[String], reasons: &[&'static str]) -> Vec<(String, i64)> {
    commands
        .iter()
        .zip(reasons)
        .filter(|(_, reason)| **reason == NO_REWRITE)
        .filter_map(|(cmd, _)| command_program(cmd))
        .map(|program| (program.to_string(), 1))
        .collect()
}

fn saturating_sum(counts: impl Iterator<Item = i64>) -> i64 {
    counts.fold(0, i64::saturating_add)
}

fn build_parse_failures(rows: Vec<(String, bool, i64)>) -> serde_json::Value {
    let total = saturating_sum(rows.iter().map(|(_, _, count)| *count));
    let recovered = saturating_sum(
        rows.iter()
            .filter(|(_, succeeded, _)| *succeeded)
            .map(|(_, _, count)| *count),
    );
    let programs = rows
        .iter()
        .filter_map(|(cmd, _, count)| {
            let cmd = cmd.trim_start();
            let cmd = cmd.strip_prefix(RTK).map_or(cmd, str::trim_start);
            Some((command_program(cmd)?.to_string(), *count))
        })
        .collect();
    serde_json::json!({
        "total": total,
        "recovered": recovered,
        "top": public_passthrough(programs, TOP_LIMIT),
    })
}

type Counts = [i64; 4];

fn add_counts<K: Ord>(sums: &mut BTreeMap<K, Counts>, key: K, counts: Counts) {
    let total = sums.entry(key).or_default();
    for (sum, count) in total.iter_mut().zip(counts) {
        *sum = sum.saturating_add(count);
    }
}

fn ranked_by_calls<K: Ord>(sums: BTreeMap<K, Counts>) -> Vec<(K, Counts)> {
    let mut ranked: Vec<(K, Counts)> = sums.into_iter().collect();
    ranked.sort_by(|a, b| b.1[0].cmp(&a.1[0]).then_with(|| a.0.cmp(&b.0)));
    ranked
}

fn public_command_stats(rows: Vec<tracking::ToolUsage>, limit: usize) -> serde_json::Value {
    let mut tools = BTreeMap::new();
    for row in rows {
        let name = public_tool(&row.tool).unwrap_or(OTHER);
        let counts = [row.calls, row.tokens_in, row.tokens_out, row.exec_ms];
        add_counts(&mut tools, name, counts);
    }
    let mut kept = BTreeMap::new();
    for (index, (name, counts)) in ranked_by_calls(tools).into_iter().enumerate() {
        add_counts(&mut kept, if index < limit { name } else { OTHER }, counts);
    }
    ranked_by_calls(kept)
        .into_iter()
        .map(|(tool, [calls, tokens_in, tokens_out, exec_ms])| {
            serde_json::json!({
                "tool": tool,
                "calls": calls,
                "tokens_in": tokens_in,
                "tokens_out": tokens_out,
                "exec_ms": exec_ms,
            })
        })
        .collect()
}

fn model_family(model: &str) -> &'static str {
    let model = model.to_ascii_lowercase();
    MODEL_FAMILIES
        .iter()
        .copied()
        .find(|family| model.contains(family))
        .unwrap_or(OTHER)
}

fn round_to_cents(amount: f64) -> f64 {
    (amount * 100.0).round() / 100.0
}

type ProxyKey = (&'static str, &'static str);
type ProxySums = (Vec<i64>, f64, f64);

fn add_proxy_sums(
    rows: &mut BTreeMap<ProxyKey, ProxySums>,
    key: ProxyKey,
    (counters, cost, cost_without): (&[i64], f64, f64),
) {
    let row = rows
        .entry(key)
        .or_insert_with(|| (vec![0; crate::llm_proxy::USAGE_COUNTERS.len()], 0.0, 0.0));
    for (sum, count) in row.0.iter_mut().zip(counters) {
        *sum = sum.saturating_add(*count);
    }
    row.1 += cost;
    row.2 += cost_without;
}

fn build_proxy_stats(usage: &[crate::llm_proxy::ModelUsage], limit: usize) -> serde_json::Value {
    let mut rows = BTreeMap::new();
    for model in usage {
        let provider = fixed_name(&PROXY_PROVIDERS, &model.provider).unwrap_or(OTHER);
        add_proxy_sums(
            &mut rows,
            (provider, model_family(&model.model)),
            (&model.counters, model.cost_usd, model.cost_without_usd),
        );
    }
    let mut ranked: Vec<(ProxyKey, ProxySums)> = rows.into_iter().collect();
    ranked.sort_by(|a, b| {
        b.1.0
            .first()
            .cmp(&a.1.0.first())
            .then_with(|| a.0.cmp(&b.0))
    });
    let mut kept = BTreeMap::new();
    for (index, (key, (sums, cost, cost_without))) in ranked.into_iter().enumerate() {
        let key = if index < limit { key } else { (OTHER, OTHER) };
        add_proxy_sums(&mut kept, key, (&sums, cost, cost_without));
    }
    kept.into_iter()
        .map(|((provider, family), (sums, cost, cost_without))| {
            let mut row = serde_json::Map::new();
            row.insert("provider".into(), serde_json::json!(provider));
            row.insert("family".into(), serde_json::json!(family));
            for ((name, _), sum) in crate::llm_proxy::USAGE_COUNTERS.iter().zip(sums) {
                row.insert((*name).into(), serde_json::json!(sum));
            }
            row.insert("cost_usd".into(), serde_json::json!(round_to_cents(cost)));
            row.insert(
                "cost_without_usd".into(),
                serde_json::json!(round_to_cents(cost_without)),
            );
            serde_json::Value::Object(row)
        })
        .collect()
}

fn detect_agents() -> Vec<&'static str> {
    if user_dirs::home().is_none() {
        return Vec::new();
    }
    crate::hooks::hook_check::configured_agents()
}

fn is_ci() -> bool {
    crate::core::user_env::var("CI").is_some_and(|value| {
        !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "" | "0" | "false"
        )
    })
}

fn window_start() -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now() - chrono::Duration::days(WINDOW_DAYS as i64)
}

fn or_null(value: Option<serde_json::Value>) -> serde_json::Value {
    value.unwrap_or(serde_json::Value::Null)
}

fn read_or_null<T>(
    tracker: Option<&tracking::Tracker>,
    read: impl FnOnce(&tracking::Tracker) -> anyhow::Result<T>,
    build: impl FnOnce(T) -> serde_json::Value,
) -> serde_json::Value {
    or_null(tracker.and_then(|t| read(t).ok()).map(build))
}

fn usage_fields(sources: &Sources) -> serde_json::Map<String, serde_json::Value> {
    let since = window_start();
    let tracker = sources.tracker;
    let deferred = tracker.and_then(|t| t.deferred_hook_commands(since, DEFER_SCAN_LIMIT).ok());
    let reasons = deferred.as_deref().map(defer_reasons);
    let fields = [
        (
            "hook_defers_30d",
            or_null(reasons.as_deref().map(build_hook_defers)),
        ),
        (
            "hook_unrewritten_top",
            or_null(
                deferred
                    .as_deref()
                    .zip(reasons.as_deref())
                    .map(|(commands, reasons)| {
                        serde_json::json!(public_passthrough(
                            unrewritten_programs(commands, reasons),
                            UNREWRITTEN_LIMIT
                        ))
                    }),
            ),
        ),
        (
            "parse_failures_30d",
            read_or_null(
                tracker,
                |t| t.parse_failure_commands(since),
                build_parse_failures,
            ),
        ),
        ("agents", serde_json::json!(detect_agents())),
        ("is_ci", serde_json::json!(is_ci())),
        (
            "command_stats_30d",
            read_or_null(
                tracker,
                |t| t.tool_usage_since(since),
                |rows| public_command_stats(rows, COMMAND_STATS_LIMIT),
            ),
        ),
        (
            "hook_decisions_30d",
            read_or_null(
                tracker,
                |t| t.hook_decision_counts(since),
                build_hook_decisions,
            ),
        ),
        (
            "engine_30d",
            read_or_null(
                tracker,
                |t| t.attribution_entries(WINDOW_DAYS),
                |entries| build_engine_stats(entries, ENGINE_STATS_LIMIT),
            ),
        ),
        (
            "pipeline_status",
            build_pipeline_status(sources.pipeline_status.as_ref()),
        ),
        (
            "proxy_30d",
            or_null(
                sources
                    .proxy
                    .as_deref()
                    .map(|usage| build_proxy_stats(usage, PROXY_STATS_LIMIT)),
            ),
        ),
    ];
    fields
        .into_iter()
        .map(|(name, value)| (name.to_string(), value))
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

/// The send-thread half: acquires the process-scoped in-flight lock,
/// prepares the payload, sends the request, and only then records
/// `.telemetry_last_ping`. If the command exits or the request fails before
/// `send` returns `Ok`, the OS drops the lock on exit and the marker stays
/// untouched so the next invocation can still send. Returns whether a request
/// went out.
fn run_ping<P, E>(
    marker: &Path,
    prepare: impl FnOnce() -> P,
    send: impl FnOnce(P) -> Result<(), E>,
) -> Result<bool, E> {
    let Some(_guard) = try_acquire_inflight_lock(marker) else {
        return Ok(false);
    };
    if !ping_due(marker) {
        return Ok(false);
    }
    let payload = prepare();
    // Re-check after payload preparation in case another process updated the
    // marker directly while we were building stats.
    if !ping_due(marker) {
        return Ok(false);
    }
    send(payload)?;
    touch_marker(marker);
    Ok(true)
}

fn send_ping(marker: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let url = endpoint_url().ok_or("no telemetry URL")?;
    send_ping_to(marker, url)
}

fn send_ping_to(marker: &Path, url: &str) -> Result<(), Box<dyn std::error::Error>> {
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

struct Sources<'a> {
    tracker: Option<&'a tracking::Tracker>,
    recall: &'a [crate::core::retriever::RecallStat],
    pipeline_status: Option<serde_json::Value>,
    proxy: Option<Vec<crate::llm_proxy::ModelUsage>>,
}

fn build_payload() -> serde_json::Value {
    let tracker = tracking::Tracker::new().ok();
    let recall = crate::core::retriever::stats_snapshot().unwrap_or_default();
    payload_from(&Sources {
        tracker: tracker.as_ref(),
        recall: &recall,
        pipeline_status: crate::core::pipeline_config::read_status_written_since(
            window_start().into(),
        ),
        proxy: crate::llm_proxy::usage_by_model_since(window_start()),
    })
}

fn payload_from(sources: &Sources) -> serde_json::Value {
    let tracker = sources.tracker;
    let recall = sources.recall;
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

    let mut payload = serde_json::json!({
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
    });
    if let Some(fields) = payload.as_object_mut() {
        fields.extend(usage_fields(sources));
    }
    payload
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
    if let Some(cwd) = user_dirs::working_dir()
        && cwd.join(LEGACY_PROJECT_CLAUDE_HOOK).exists()
    {
        return "claude".to_string();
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

pub fn telemetry_lock_path() -> PathBuf {
    telemetry_lock_path_for(&telemetry_marker_path())
}

fn telemetry_lock_path_for(marker: &Path) -> PathBuf {
    marker.with_file_name(".telemetry_ping.lock")
}

fn ping_due(marker: &Path) -> bool {
    let fresh = std::fs::metadata(marker)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|elapsed| elapsed.as_secs() < PING_INTERVAL_SECS);
    !fresh
}

/// Acquires an exclusive non-blocking OS lock for an in-flight ping.
/// The lock is bound to the open file handle, so if the CLI process exits
/// while DNS/TCP/TLS is still running, the kernel releases it immediately
/// without marking `.telemetry_last_ping`.
fn try_acquire_inflight_lock(marker: &Path) -> Option<std::fs::File> {
    let lock_path = telemetry_lock_path_for(marker);
    if let Some(parent) = lock_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = crate::core::utils::create_private_dir(parent);
    }
    let file = crate::core::utils::open_private(
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true),
        &lock_path,
    )
    .ok()?;
    file.try_lock().ok().map(|()| file)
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
    fn successful_ping_writes_the_marker_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join(".telemetry_last_ping");
        let mut sends = 0usize;

        let first = run_ping(
            &marker,
            || "payload",
            |_| {
                sends += 1;
                Ok::<(), ()>(())
            },
        );
        let second = run_ping(
            &marker,
            || panic!("fresh marker must skip payload preparation"),
            |()| -> Result<(), ()> { panic!("a second process must not send the same day's ping") },
        );

        assert_eq!(first, Ok(true));
        assert_eq!(second, Ok(false));
        assert_eq!(sends, 1);
        assert!(marker.exists());
        assert!(!ping_due(&marker));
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
        assert_eq!(
            run_ping(&marker, || "payload", |_| Ok::<(), ()>(())),
            Ok(true)
        );
        assert!(!ping_due(&marker));
    }

    #[test]
    fn marker_is_not_written_until_send_succeeds() {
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
                    !marker.exists(),
                    "the marker must stay absent while the request is in flight"
                );
                posted = Some(payload);
                Ok::<(), ()>(())
            },
        );

        assert_eq!(sent, Ok(true));
        assert_eq!(posted, Some("payload"), "the claimed ping must be sent");
        assert!(marker.exists());
        assert!(!ping_due(&marker));
    }

    #[test]
    fn failed_send_leaves_marker_untouched_so_next_run_retries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join(".telemetry_last_ping");

        let failed = run_ping(&marker, || "payload", |_| Err("connect failed"));
        assert_eq!(failed, Err("connect failed"));
        assert!(
            !marker.exists(),
            "a failed or aborted send must not spend the day's ping"
        );
        assert!(ping_due(&marker));

        let retried = run_ping(&marker, || "payload", |_| Ok::<(), &str>(()));
        assert_eq!(retried, Ok(true));
        assert!(marker.exists());
        assert!(!ping_due(&marker));
    }

    #[test]
    fn inflight_lock_blocks_concurrent_send_and_releases_on_drop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join(".telemetry_last_ping");

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        let marker_first = marker.clone();
        let first = std::thread::spawn(move || {
            run_ping(
                &marker_first,
                || "payload",
                |_| {
                    entered_tx.send(()).expect("signal entered");
                    release_rx.recv().expect("wait release");
                    Err::<(), &str>("aborted")
                },
            )
        });

        entered_rx.recv().expect("first thread inside send");

        let concurrent = run_ping(
            &marker,
            || panic!("concurrent caller must skip payload build while lock is held"),
            |()| -> Result<(), &str> { panic!("concurrent caller must not send duplicate ping") },
        );
        assert_eq!(concurrent, Ok(false));

        release_tx.send(()).expect("release first thread");
        assert_eq!(first.join().expect("join first"), Err("aborted"));
        assert!(!marker.exists());

        let after = run_ping(&marker, || "payload", |_| Ok::<(), &str>(()));
        assert_eq!(after, Ok(true));
        assert!(marker.exists());
    }

    #[test]
    fn failed_http_post_does_not_spend_marker_and_subsequent_post_succeeds() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join(".telemetry_last_ping");

        // First server closes immediately without responding, simulating an aborted/failed POST.
        let closed_listener = TcpListener::bind("127.0.0.1:0").expect("bind closed listener");
        let closed_addr = closed_listener.local_addr().expect("local addr");
        let closed_handle = std::thread::spawn(move || {
            if let Ok((stream, _)) = closed_listener.accept() {
                drop(stream);
            }
        });

        let err = send_ping_to(&marker, &format!("http://{closed_addr}/ping"));
        closed_handle.join().expect("join closed listener");
        assert!(err.is_err());
        assert!(
            !marker.exists(),
            "connection reset before HTTP 200 must leave marker untouched"
        );

        // Second server accepts the POST and answers 200 OK.
        let ok_listener = TcpListener::bind("127.0.0.1:0").expect("bind ok listener");
        let ok_addr = ok_listener.local_addr().expect("local addr");
        let ok_handle = std::thread::spawn(move || {
            let (mut stream, _) = ok_listener.accept().expect("accept ok");
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).expect("read request");
            let req_text = String::from_utf8_lossy(&buf[..n]).into_owned();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .expect("write 200");
            req_text
        });

        send_ping_to(&marker, &format!("http://{ok_addr}/ping")).expect("second post succeeds");
        let req_text = ok_handle.join().expect("join ok listener");
        assert!(req_text.starts_with("POST /ping HTTP/"));
        assert!(marker.exists());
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
    const HOOK_TYPES: [&str; 19] = [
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
        "omp",
        "windsurf",
        "cline",
        "kilocode",
        "kimi",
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

    fn sources<'a>(
        tracker: Option<&'a tracking::Tracker>,
        recall: &'a [crate::core::retriever::RecallStat],
    ) -> Sources<'a> {
        Sources {
            tracker,
            recall,
            pipeline_status: None,
            proxy: None,
        }
    }

    fn slice(pipeline: &str, subject: &str) -> String {
        format!("{pipeline}{}{subject}", tracking::PIPELINE_SLICE_SEP)
    }

    fn seed_hostile_engine_rows(tracker: &tracking::Tracker) {
        for (site, kind, name) in [
            ("hook", "method", "acme-method".to_string()),
            ("hook", "rule", "acme rule for /Users/alice".to_string()),
            ("hook", "pipeline", "acme-pipeline".to_string()),
            ("hook", "pipeline-slice", slice("acme-pipe", "zzprivate")),
            (
                "hook",
                "pipeline-slice",
                "zzprivate-no-separator".to_string(),
            ),
            ("hook", "recovery", "alice".to_string()),
            ("hook", "llm-spend", "acme-upstream".to_string()),
            ("task", "task", "s3cr3t-task".to_string()),
            ("task", "worker-spend", "s3cr3t-task".to_string()),
            ("acme-site", "method", "cap".to_string()),
            ("hook", "acme-kind", "cap".to_string()),
        ] {
            tracker
                .record_attribution(site, kind, &name, 100, 40)
                .expect("record attribution");
        }
        tracker
            .record_hook_decision(
                "alice-session",
                "toolu_acme",
                "/Users/alice/zzprivate",
                "acmectl --token s3cr3t",
                tracking::HookOutcome::Allow,
                Some("rtk acmectl --token s3cr3t"),
                "0",
            )
            .expect("record hook decision");
        for (id, cmd) in [
            (
                "toolu_acme_2",
                "ACME_TOKEN=s3cr3t /Users/alice/bin/acmectl sync",
            ),
            ("toolu_acme_3", "echo $(cat /Users/alice/zzprivate)"),
            ("toolu_acme_4", "rtk acmectl --token s3cr3t"),
        ] {
            tracker
                .record_hook_decision(
                    "alice-session",
                    id,
                    "/Users/alice/zzprivate",
                    cmd,
                    tracking::HookOutcome::Defer,
                    None,
                    "0",
                )
                .expect("record hook decision");
        }
        tracker
            .record_parse_failure("zzprivate-tool /Users/alice", "s3cr3t in acme output", true)
            .expect("record parse failure");
    }

    fn hostile_status() -> serde_json::Value {
        serde_json::json!({
            "fell_back": true,
            "pipeline": "acme-pipeline",
            "diagnostics": [
                {"code": "E003", "severity": "error", "message": "/Users/alice/zzprivate.toml: bad"},
                {"code": "acme", "severity": "s3cr3t", "message": "zzprivate"},
                {"code": {"alice": 1}},
            ],
            "alice": "zzprivate",
        })
    }

    fn model_usage(provider: &str, model: &str, each: i64) -> crate::llm_proxy::ModelUsage {
        crate::llm_proxy::ModelUsage {
            provider: provider.to_string(),
            model: model.to_string(),
            counters: vec![each; crate::llm_proxy::USAGE_COUNTERS.len()],
            cost_usd: 0.256,
            cost_without_usd: 0.5,
        }
    }

    #[test]
    fn the_payload_carries_no_private_name() {
        let recall = vec![
            stat("uv_run_deploy_acme", "sqlite", 3, 1),
            stat("zzprivate", "tee", 2, 0),
            stat("grep", "zzprivate-mode", 1, 0),
        ];
        let tracker = hostile_tracker();
        seed_hostile_engine_rows(&tracker);
        let payload = payload_from(&Sources {
            tracker: Some(&tracker),
            recall: &recall,
            pipeline_status: Some(hostile_status()),
            proxy: Some(vec![
                model_usage("acme-gateway", "zzprivate-sonnet-ft", 3),
                model_usage("anthropic", "alice/s3cr3t-deployment", 2),
            ]),
        })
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
        let payload = payload_from(&sources(Some(&hostile_tracker()), &[]));
        assert_eq!(
            payload_strings(&payload, "top_commands"),
            ["git", "other", "rake"]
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
    fn engine_savings_keep_fixed_names_and_fold_the_rest() {
        let tracker = tracking::Tracker::new_in_memory().expect("in-memory tracker");
        seed_hostile_engine_rows(&tracker);
        for (site, kind, name) in [
            ("hook", "method", "cap".to_string()),
            ("hook", "method", "cap".to_string()),
            ("shadow", "pipeline", "rtk:default".to_string()),
            ("hook", "pipeline-slice", slice("rtk:default", "shell")),
            ("hook", "rule", "another private rule".to_string()),
            ("hook", "recovery", "recall".to_string()),
        ] {
            tracker
                .record_attribution(site, kind, &name, 1000, 300)
                .expect("record attribution");
        }
        let stats = build_engine_stats(
            tracker.attribution_entries(30).expect("query"),
            ENGINE_STATS_LIMIT,
        );
        let rows: Vec<String> = stats
            .as_array()
            .expect("an array")
            .iter()
            .map(|row| {
                format!(
                    "{} {} [{}] names={} calls={} in={} out={}",
                    row["site"].as_str().expect("site"),
                    row["kind"].as_str().expect("kind"),
                    row["name"].as_str().expect("name"),
                    row["names"],
                    row["calls"],
                    row["tokens_in"],
                    row["tokens_out"],
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                "hook llm-spend [all] names=1 calls=1 in=100 out=40",
                "hook method [cap] names=1 calls=2 in=2000 out=600",
                "hook method [other] names=1 calls=1 in=100 out=40",
                "hook pipeline [custom] names=1 calls=1 in=100 out=40",
                "hook pipeline-slice [custom other] names=1 calls=1 in=100 out=40",
                "hook pipeline-slice [rtk:default shell] names=1 calls=1 in=1000 out=300",
                "hook recovery [other] names=1 calls=1 in=100 out=40",
                "hook recovery [recall] names=1 calls=1 in=1000 out=300",
                "hook rule [all] names=2 calls=2 in=1100 out=340",
                "shadow pipeline [rtk:default] names=1 calls=1 in=1000 out=300",
                "task task [all] names=1 calls=1 in=100 out=40",
                "task worker-spend [all] names=1 calls=1 in=100 out=40",
            ]
        );
    }

    fn engine_entry(site: &str, kind: &str, name: &str, calls: i64) -> tracking::AttributionEntry {
        tracking::AttributionEntry {
            site: site.to_string(),
            kind: kind.to_string(),
            name: name.to_string(),
            calls,
            tokens_in: calls.saturating_mul(10),
            tokens_out: calls,
        }
    }

    #[test]
    fn engine_rows_past_the_limit_are_folded_per_site_and_kind() {
        let mut entries = vec![
            engine_entry("task", "task", "private task", 1),
            engine_entry("shadow", "pipeline", "rtk:default", 2),
        ];
        for (index, method) in ENGINE_METHODS.iter().enumerate() {
            entries.push(engine_entry("hook", "method", method, 1000 - index as i64));
            entries.push(engine_entry("shadow", "method", method, 100 - index as i64));
        }
        let stats = build_engine_stats(entries, ENGINE_METHODS.len() + 2);
        let rows = stats.as_array().expect("an array");
        assert_eq!(rows.len(), ENGINE_METHODS.len() + 5);
        let row = |site: &str, kind: &str, name: &str| {
            rows.iter()
                .find(|row| row["site"] == site && row["kind"] == kind && row["name"] == name)
                .cloned()
        };
        assert!(row("hook", "method", "redact").is_some());
        assert!(row("hook", "method", OTHER).is_none());
        assert!(row("shadow", "method", ENGINE_METHODS[1]).is_some());
        assert!(row("shadow", "method", ENGINE_METHODS[2]).is_none());
        let folded = row("shadow", "method", OTHER).expect("the folded methods");
        let methods = ENGINE_METHODS.len() as i64;
        let calls: i64 = (2..methods).map(|index| 100 - index).sum();
        assert_eq!(folded["names"], serde_json::json!(methods - 2));
        assert_eq!(folded["calls"], serde_json::json!(calls));
        assert_eq!(folded["tokens_in"], serde_json::json!(calls * 10));
        assert_eq!(
            row("shadow", "pipeline", OTHER).expect("the folded pipeline")["calls"],
            serde_json::json!(2)
        );
        assert_eq!(
            row("task", "task", ALL).expect("the tasks")["calls"],
            serde_json::json!(1)
        );
    }

    #[test]
    fn proxy_rows_past_the_limit_are_folded_into_other() {
        let usage = vec![
            model_usage("anthropic", "claude-sonnet-5-5", 9),
            model_usage("anthropic", "claude-opus-5-5", 7),
            model_usage("openai", "gpt-5", 3),
            model_usage("google", "gemini-3", 2),
        ];
        let stats = build_proxy_stats(&usage, 2);
        let rows: Vec<(&str, &str, i64)> = stats
            .as_array()
            .expect("an array")
            .iter()
            .map(|row| {
                (
                    row["provider"].as_str().expect("a provider"),
                    row["family"].as_str().expect("a family"),
                    row["requests"].as_i64().expect("a count"),
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("anthropic", "opus", 7),
                ("anthropic", "sonnet", 9),
                (OTHER, OTHER, 5)
            ]
        );
        assert_eq!(stats[2]["cost_usd"], serde_json::json!(0.51));
    }

    #[test]
    fn the_largest_usage_tables_fit_in_a_ping() {
        let largest = i64::MAX;
        let mut entries = Vec::new();
        for site in ENGINE_SITES {
            for kind in ["rule", "llm-spend", "worker-spend", "task"] {
                entries.push(engine_entry(site, kind, "any", largest));
            }
            for method in ENGINE_METHODS {
                entries.push(engine_entry(site, "method", method, largest));
            }
            for pipeline in BUILTIN_PIPELINES {
                entries.push(engine_entry(site, "pipeline", pipeline, largest));
                for subject in ENGINE_SUBJECTS {
                    let name = slice(pipeline, subject);
                    entries.push(engine_entry(site, "pipeline-slice", &name, largest));
                }
            }
            for tool in PUBLIC_WORD_NAMES.split_whitespace() {
                entries.push(engine_entry(site, "recovery", tool, largest));
            }
        }
        let engine = build_engine_stats(entries, ENGINE_STATS_LIMIT);
        let mut usage = Vec::new();
        for provider in PROXY_PROVIDERS.iter().chain(&["acme"]) {
            for family in MODEL_FAMILIES.iter().chain(&["private"]) {
                let mut model = model_usage(provider, family, largest);
                model.cost_usd = 1e15;
                model.cost_without_usd = 1e15;
                usage.push(model);
            }
        }
        let proxy = build_proxy_stats(&usage, PROXY_STATS_LIMIT);
        let tools = PUBLIC_TOOL_NAMES
            .split_whitespace()
            .map(|tool| tracking::ToolUsage {
                tool: tool.to_string(),
                calls: largest,
                tokens_in: largest,
                tokens_out: largest,
                exec_ms: largest,
            })
            .collect();
        let commands = public_command_stats(tools, COMMAND_STATS_LIMIT);
        let bytes = [engine, proxy, commands]
            .iter()
            .map(|table| table.to_string().len())
            .sum::<usize>();
        assert!(bytes < 24_000, "{bytes} bytes");
    }

    #[test]
    fn meta_command_counters_stay_out_of_the_engine_stats() {
        let tracker = tracking::Tracker::new_in_memory().expect("in-memory tracker");
        tracker.record_meta_use("gain").expect("record meta use");
        let stats = build_engine_stats(
            tracker.attribution_entries(30).expect("query"),
            ENGINE_STATS_LIMIT,
        );
        assert_eq!(stats, serde_json::json!([]));
    }

    #[cfg(feature = "engine")]
    #[test]
    fn every_name_the_engine_writes_is_public() {
        use rtk_engine::block::{HOOK_SUBJECTS, PROXY_PARTS};
        use rtk_engine::registry::{METHODS, names};
        let methods = METHODS
            .iter()
            .map(|method| method.name())
            .chain(names::RESERVED.iter().copied())
            .chain([
                names::CCR,
                names::CACHE_ALIGN,
                names::RETIRE_POINTER,
                names::RTK_AWARENESS,
                names::TERSE_OUTPUT,
                names::ROUTE_TASKS,
            ]);
        for method in methods {
            assert!(
                fixed_name(&ENGINE_METHODS, method).is_some(),
                "{method} is missing from ENGINE_METHODS"
            );
        }
        for subject in HOOK_SUBJECTS.iter().chain(PROXY_PARTS) {
            assert!(
                fixed_name(&ENGINE_SUBJECTS, subject.as_str()).is_some(),
                "{} is missing from ENGINE_SUBJECTS",
                subject.as_str()
            );
        }
        assert_eq!(rtk_engine::pipeline::BUILTIN_NAMES, BUILTIN_PIPELINES);
        for code in [
            rtk_engine::pipeline::Code::Load,
            rtk_engine::pipeline::Code::E001,
            rtk_engine::pipeline::Code::W025,
        ] {
            assert!(is_diagnostic_code(code.as_str()), "{}", code.as_str());
        }
    }

    #[test]
    fn pipeline_load_problems_are_reported_by_code() {
        assert_eq!(build_pipeline_status(None), serde_json::Value::Null);
        let status = serde_json::json!({
            "fell_back": false,
            "pipeline": "rtk:default",
            "diagnostics": [
                {"code": "W004", "message": "m"},
                {"code": "W004", "message": "m"},
                {"code": "E000", "message": "m"},
            ],
        });
        assert_eq!(
            build_pipeline_status(Some(&status)),
            serde_json::json!({
                "fell_back": false,
                "pipeline": "rtk:default",
                "codes": {"E000": 1, "W004": 2},
            })
        );
        assert_eq!(
            build_pipeline_status(Some(&hostile_status())),
            serde_json::json!({
                "fell_back": true,
                "pipeline": "custom",
                "codes": {"E003": 1},
            })
        );
        assert_eq!(
            build_pipeline_status(Some(&serde_json::json!("not an object"))),
            serde_json::json!({"fell_back": false, "pipeline": null, "codes": {}})
        );
    }

    #[test]
    fn a_diagnostic_code_is_a_letter_and_three_digits() {
        for code in ["E000", "E020", "W025"] {
            assert!(is_diagnostic_code(code), "{code}");
        }
        for code in ["", "E00", "E0000", "X001", "e001", "E0a1", "Wé1"] {
            assert!(!is_diagnostic_code(code), "{code}");
        }
    }

    #[test]
    fn hook_decisions_always_carry_the_four_outcomes() {
        assert_eq!(
            build_hook_decisions(Vec::new()),
            serde_json::json!({"allow": 0, "ask": 0, "deny": 0, "defer": 0})
        );
        assert_eq!(
            build_hook_decisions(vec![("allow", 3), ("defer", 1), ("zzprivate", 9)]),
            serde_json::json!({"allow": 3, "ask": 0, "deny": 0, "defer": 1})
        );
        for outcome in [
            tracking::HookOutcome::Allow,
            tracking::HookOutcome::Ask,
            tracking::HookOutcome::Deny,
            tracking::HookOutcome::Defer,
        ] {
            assert!(HOOK_DECISIONS.contains(&outcome.to_string().as_str()));
        }
    }

    fn tool_usage(tool: &str, calls: i64) -> tracking::ToolUsage {
        tracking::ToolUsage {
            tool: tool.to_string(),
            calls,
            tokens_in: calls * 100,
            tokens_out: calls * 10,
            exec_ms: calls,
        }
    }

    #[test]
    fn command_stats_fold_private_and_extra_tools_into_other() {
        let rows = vec![
            tool_usage("git", 5),
            tool_usage("acmectl", 4),
            tool_usage("cargo", 3),
            tool_usage("zzprivate.sh", 2),
            tool_usage("make", 1),
        ];
        assert_eq!(
            public_command_stats(rows, 3),
            serde_json::json!([
                {"tool": "other", "calls": 7, "tokens_in": 700, "tokens_out": 70, "exec_ms": 7},
                {"tool": "git", "calls": 5, "tokens_in": 500, "tokens_out": 50, "exec_ms": 5},
                {"tool": "cargo", "calls": 3, "tokens_in": 300, "tokens_out": 30, "exec_ms": 3},
            ])
        );
        assert_eq!(public_command_stats(Vec::new(), 3), serde_json::json!([]));
    }

    #[test]
    fn proxy_usage_is_grouped_by_provider_and_model_family() {
        let usage = vec![
            model_usage("anthropic", "claude-sonnet-4-5", 2),
            model_usage("anthropic", "claude-SONNET-5-5", 3),
            model_usage("acme-gateway", "zzprivate-model", 1),
        ];
        let stats = build_proxy_stats(&usage, PROXY_STATS_LIMIT);
        let rows = stats.as_array().expect("an array");
        assert_eq!(rows.len(), 2);
        assert_eq!(
            (&rows[0]["provider"], &rows[0]["family"]),
            (
                &serde_json::json!("anthropic"),
                &serde_json::json!("sonnet")
            )
        );
        assert_eq!(
            (&rows[1]["provider"], &rows[1]["family"]),
            (&serde_json::json!("other"), &serde_json::json!("other"))
        );
        for (name, _) in crate::llm_proxy::USAGE_COUNTERS {
            assert_eq!(rows[0][name], serde_json::json!(5), "{name}");
            assert_eq!(rows[1][name], serde_json::json!(1), "{name}");
        }
        assert_eq!(rows[0]["cost_usd"], serde_json::json!(0.51));
        assert_eq!(rows[0]["cost_without_usd"], serde_json::json!(1.0));
        assert_eq!(
            rows[0].as_object().expect("an object").len(),
            crate::llm_proxy::USAGE_COUNTERS.len() + 4
        );
        assert_eq!(
            build_proxy_stats(&[], PROXY_STATS_LIMIT),
            serde_json::json!([])
        );
    }

    #[test]
    fn a_source_that_cannot_be_read_is_reported_as_null() {
        let payload = payload_from(&sources(None, &[]));
        assert!(payload["agents"].is_array());
        assert!(payload["is_ci"].is_boolean());
        for field in [
            "command_stats_30d",
            "hook_decisions_30d",
            "engine_30d",
            "pipeline_status",
            "proxy_30d",
            "hook_defers_30d",
            "hook_unrewritten_top",
            "parse_failures_30d",
        ] {
            assert_eq!(payload[field], serde_json::Value::Null, "{field}");
        }
    }

    #[test]
    fn a_source_that_holds_nothing_is_reported_as_zero() {
        let tracker = tracking::Tracker::new_in_memory().expect("in-memory tracker");
        let payload = payload_from(&Sources {
            tracker: Some(&tracker),
            recall: &[],
            pipeline_status: None,
            proxy: Some(Vec::new()),
        });
        assert_eq!(payload["command_stats_30d"], serde_json::json!([]));
        assert_eq!(
            payload["hook_decisions_30d"],
            serde_json::json!({"allow": 0, "ask": 0, "deny": 0, "defer": 0})
        );
        assert_eq!(payload["engine_30d"], serde_json::json!([]));
        assert_eq!(payload["pipeline_status"], serde_json::Value::Null);
        assert_eq!(payload["proxy_30d"], serde_json::json!([]));
        assert_eq!(
            payload["hook_defers_30d"],
            serde_json::json!({"already_rtk": 0, "no_rewrite": 0, "unattestable": 0, "withheld": 0})
        );
        assert_eq!(payload["hook_unrewritten_top"], serde_json::json!([]));
        assert_eq!(
            payload["parse_failures_30d"],
            serde_json::json!({"total": 0, "recovered": 0, "top": []})
        );
    }

    #[test]
    fn the_payload_reports_what_the_tracker_holds() {
        let tracker = hostile_tracker();
        seed_hostile_engine_rows(&tracker);
        let payload = payload_from(&sources(Some(&tracker), &[]));
        assert_eq!(payload["hook_decisions_30d"]["allow"], serde_json::json!(1));
        assert_eq!(
            payload["hook_defers_30d"],
            serde_json::json!({"already_rtk": 1, "no_rewrite": 1, "unattestable": 1, "withheld": 0})
        );
        assert_eq!(
            payload["hook_unrewritten_top"],
            serde_json::json!(["other:1"])
        );
        assert_eq!(
            payload["parse_failures_30d"],
            serde_json::json!({"total": 1, "recovered": 1, "top": ["other:1"]})
        );
        let tools: Vec<&str> = payload["command_stats_30d"]
            .as_array()
            .expect("an array")
            .iter()
            .map(|row| row["tool"].as_str().expect("a tool"))
            .collect();
        assert_eq!(tools, ["other", "git", "rake"]);
        assert!(
            !payload["engine_30d"]
                .as_array()
                .expect("an array")
                .is_empty()
        );
    }

    fn commands(list: &[&str]) -> Vec<String> {
        list.iter().map(|cmd| cmd.to_string()).collect()
    }

    #[test]
    fn a_deferred_command_gets_one_of_four_reasons() {
        for (cmd, reason) in [
            ("htop", NO_REWRITE),
            ("FOO=1 /usr/local/bin/htop -d 5", NO_REWRITE),
            ("cd /tmp && htop", NO_REWRITE),
            ("git status", WITHHELD),
            ("LANG=C git -C /tmp log -5", WITHHELD),
            ("cd /tmp && git status", WITHHELD),
            ("rtk git status", ALREADY_RTK),
            ("RTK_TEE=0 rtk git status", ALREADY_RTK),
            ("MSG='two words' env LANG=C rtk git status", ALREADY_RTK),
            ("echo $(date)", UNATTESTABLE),
            ("rtk git log > out.txt", UNATTESTABLE),
            ("", NO_REWRITE),
        ] {
            assert_eq!(defer_reason(cmd), reason, "{cmd}");
        }
    }

    #[test]
    fn the_program_is_the_word_after_the_env_prefix() {
        for (cmd, program) in [
            ("htop -d 5", Some("htop")),
            ("FOO=1 /usr/local/bin/htop", Some("htop")),
            ("MSG='two words' env LANG=C git status", Some("git")),
            ("C:\\tools\\git.exe status", Some("git.exe")),
            ("", None),
        ] {
            assert_eq!(command_program(cmd), program, "{cmd}");
        }
    }

    #[test]
    fn deferred_commands_are_counted_by_reason_and_public_program() {
        let deferred = commands(&[
            "htop",
            "htop -d 5",
            "acmectl sync",
            "rtk git status",
            "echo $(date)",
            "git status",
            "git status",
            "cargo test",
        ]);
        let reasons = defer_reasons(&deferred);
        assert_eq!(
            build_hook_defers(&reasons),
            serde_json::json!({
                "already_rtk": 1,
                "no_rewrite": 3,
                "unattestable": 1,
                "withheld": 3
            })
        );
        assert_eq!(
            public_passthrough(unrewritten_programs(&deferred, &reasons), 10),
            ["htop:2", "other:1"]
        );
        assert_eq!(
            build_hook_defers(&[]),
            serde_json::json!({
                "already_rtk": 0,
                "no_rewrite": 0,
                "unattestable": 0,
                "withheld": 0
            })
        );
    }

    #[test]
    fn parse_failures_report_counts_and_public_programs() {
        let rows = vec![
            ("pnpm list".to_string(), true, 2),
            ("rtk pnpm list --depth 0".to_string(), false, 1),
            ("zzprivate-tool run".to_string(), true, 4),
            ("  ".to_string(), false, 1),
        ];
        assert_eq!(
            build_parse_failures(rows),
            serde_json::json!({"total": 8, "recovered": 6, "top": ["other:4", "pnpm:3"]})
        );
        assert_eq!(
            build_parse_failures(Vec::new()),
            serde_json::json!({"total": 0, "recovered": 0, "top": []})
        );
    }

    #[test]
    fn a_ci_run_is_flagged() {
        use crate::core::user_env::with_vars;
        for set in ["true", "1", "woodpecker"] {
            assert!(with_vars(&[("CI", Some(set))], is_ci), "{set}");
        }
        for unset in [None, Some(""), Some("false"), Some("False"), Some("0")] {
            assert!(!with_vars(&[("CI", unset)], is_ci), "{unset:?}");
        }
    }

    #[test]
    fn every_installed_agent_is_listed() {
        in_isolated_home(|home| {
            assert_eq!(detect_agents(), Vec::<&str>::new());
            write_under(
                home,
                ".claude/settings.json",
                r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"rtk hook claude"}]}]}}"#,
            );
            write_under(
                home,
                ".gemini/settings.json",
                r#"{"hooks":{"BeforeTool":[{"matcher":"run_shell_command","hooks":[{"type":"command","command":"rtk hook gemini"}]}]}}"#,
            );
            assert_eq!(detect_agents(), ["claude", "gemini"]);
        });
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
