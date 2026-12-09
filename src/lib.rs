mod analytics;
mod cmds;
mod core;
mod discover;
#[cfg(feature = "example-plugins")]
mod example_plugins;
mod hooks;
mod learn;
mod llm_proxy;
mod parser;

// Re-export command modules for routing
use cmds::cloud::{aws_cmd, container, curl_cmd, psql_cmd, wget_cmd};
use cmds::dotnet::{binlog, dotnet_cmd, dotnet_format_report, dotnet_trx};
use cmds::git::{diff_cmd, gh_cmd, git_cmd, glab_cmd, gt_cmd};
use cmds::go::{go_cmd, golangci_cmd};
use cmds::js::{
    bun_cmd, deno_cmd, lint_cmd, next_cmd, ng_cmd, npm_cmd, playwright_cmd, pnpm_cmd, prettier_cmd,
    prisma_cmd, tsc_cmd, vitest_cmd,
};
use cmds::jvm::{gradlew_cmd, mvn_cmd};
use cmds::php::{
    ecs_cmd, paratest_cmd, pest_cmd, php_cmd, phpstan_cmd, phpt_cmd, phpunit_cmd, pint_cmd,
};
use cmds::python::{mypy_cmd, pip_cmd, pytest_cmd, ruff_cmd, sqlfluff_cmd, uv_cmd};
use cmds::ruby::{rake_cmd, rspec_cmd, rubocop_cmd};
use cmds::rust::{cargo_cmd, runner};
use cmds::scala::sbt_cmd;
use cmds::system::{
    ast_grep_cmd, ctest_cmd, deps, env_cmd, find_cmd, format_cmd, json_cmd, local_llm, log_cmd, ls,
    nix_cmd, pipe_cmd, read, search, summary, tree, wc_cmd,
};

use anyhow::{Context, Result};
use clap::error::ErrorKind;
use clap::{Args, Parser, Subcommand, ValueEnum};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Target agent for hook installation.
#[derive(Debug, Clone, Copy, PartialEq, ValueEnum)]
pub enum AgentTarget {
    /// Claude Code (default)
    Claude,
    /// Cursor Agent (editor and CLI)
    Cursor,
    /// Trae IDE
    Trae,
    /// Windsurf IDE (Cascade)
    Windsurf,
    /// Cline / Roo Code (VS Code)
    Cline,
    /// Kilo Code
    Kilocode,
    /// Google Antigravity
    Antigravity,
    /// Kimi AI
    Kimi,
    /// Pi coding agent
    Pi,
    /// Hermes CLI
    Hermes,
    /// Factory Droid CLI
    Droid,
    /// Mistral Vibe CLI
    Vibe,
    /// Oh My Pi (OMP)
    Omp,
}

#[cfg(feature = "engine")]
pub(crate) fn cli_subcommand_names() -> &'static [String] {
    static NAMES: std::sync::LazyLock<Vec<String>> = std::sync::LazyLock::new(|| {
        use clap::CommandFactory;
        Cli::command()
            .get_subcommands()
            .flat_map(|c| {
                std::iter::once(c.get_name().to_string())
                    .chain(c.get_all_aliases().map(str::to_string))
            })
            .collect()
    });
    &NAMES
}

#[derive(Parser)]
#[command(
    name = "rtk",
    version,
    about = "Rust Token Killer - Minimize LLM token consumption",
    long_about = "A high-performance CLI proxy designed to filter and summarize system outputs before they reach your LLM context."
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,

    /// Verbosity level (-v, -vv, -vvv) — only recognized before the subcommand
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,

    /// Set SKIP_ENV_VALIDATION=1 for child processes (Next.js, tsc, lint, prisma)
    #[arg(long = "skip-env", global = true)]
    skip_env: bool,
}

/// Arguments for `rtk gain`. Its own boxed struct: the variant was the
/// fattest arm in the Commands parse function, and debug builds pay the
/// sum of all arms' locals on the stack (see .cargo/config.toml).
#[derive(clap::Args, Debug)]
struct GainArgs {
    /// Filter statistics to current project (current working directory) // added
    #[arg(short, long)]
    project: bool,
    /// Show ASCII graph of daily savings
    #[arg(short, long)]
    graph: bool,
    /// Show recent command history
    #[arg(short = 'H', long)]
    history: bool,
    /// Show monthly quota savings estimate
    #[arg(short, long)]
    quota: bool,
    /// Subscription tier for quota calculation: pro, 5x, 20x
    #[arg(short, long, default_value = "20x", requires = "quota")]
    tier: String,
    /// Show detailed daily breakdown (all days)
    #[arg(short, long)]
    daily: bool,
    /// Show weekly breakdown
    #[arg(short, long)]
    weekly: bool,
    /// Show monthly breakdown
    #[arg(short, long)]
    monthly: bool,
    /// Show all time breakdowns (daily + weekly + monthly)
    #[arg(short, long)]
    all: bool,
    /// Output format: text, json, csv
    #[arg(short, long, default_value = "text")]
    format: String,
    /// Show parse failure log (commands that fell back to raw execution)
    #[arg(short = 'F', long)]
    failures: bool,
    /// Show recall efficiency per filter (elisions vs agent recalls)
    #[arg(long)]
    recalls: bool,
    /// Reset token savings and recall stats to zero
    #[arg(long)]
    reset: bool,
    /// Skip confirmation prompt when resetting
    #[arg(long, requires = "reset")]
    yes: bool,
    /// Live full-screen dashboard (command-filtering + LLM-proxy savings)
    #[arg(long, conflicts_with = "text")]
    watch: bool,
    /// Force the static text view even if `rtk llm-proxy` is running
    /// (which otherwise auto-launches --watch on a bare `rtk gain`)
    #[arg(long, conflicts_with = "watch")]
    text: bool,
    /// Per-method savings attribution (hook + proxy sites)
    #[arg(long)]
    by_method: bool,
    /// Per-rule savings attribution (which pipeline rule fired)
    #[arg(long)]
    by_rule: bool,
    /// Savings aggregated by token layer (read, tool_result, history, ...)
    #[arg(long)]
    by_layer: bool,
    /// Per-pipeline savings attribution (hook + proxy sites)
    #[arg(long)]
    by_pipeline: bool,
    /// One pipeline's savings, sliced by where they land (which tool
    /// outputs the hooks trimmed; which methods compressed billed input)
    #[arg(long, value_name = "NAME")]
    pipeline: Option<String>,
    /// What shadow rules would have saved (recorded, never emitted)
    #[arg(long)]
    shadow: bool,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// List directory contents with token-optimized output (proxy to native ls)
    Ls {
        /// Arguments passed to ls (supports all native ls flags like -l, -a, -h, -R)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Directory tree with token-optimized output (proxy to native tree)
    Tree {
        /// Arguments passed to tree (supports all native tree flags like -L, -d, -a)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Read file with intelligent filtering
    Read {
        /// Files to read (supports multiple, like cat)
        #[arg(required = true, num_args = 1..)]
        files: Vec<PathBuf>,
        /// Filter: none (default, full content), minimal, aggressive
        #[arg(short, long, default_value = "none")]
        level: core::filter::FilterLevel,
        /// Structural preview capped at N lines (keeps signatures and imports;
        /// not the first N lines — use --head-lines for that)
        #[arg(short, long, conflicts_with_all = ["head_lines", "tail_lines"])]
        max_lines: Option<usize>,
        /// Keep only the first N lines (byte-exact at the default --level none
        /// with -n off; --level and -n still transform the window)
        #[arg(long, conflicts_with_all = ["max_lines", "tail_lines"])]
        head_lines: Option<usize>,
        /// Keep only last N lines
        #[arg(long, conflicts_with_all = ["max_lines", "head_lines"])]
        tail_lines: Option<usize>,
        /// Show line numbers
        #[arg(short = 'n', long)]
        line_numbers: bool,
    },

    /// Generate 2-line technical summary (heuristic-based)
    Smart {
        /// File to analyze
        file: PathBuf,
        /// Model: heuristic
        #[arg(short, long, default_value = "heuristic")]
        model: String,
        /// Force model download
        #[arg(long)]
        force_download: bool,
    },

    /// Git commands with compact output
    Git {
        // Backticks would leak into clap's --help text, so silence rustdoc here instead.
        #[allow(rustdoc::invalid_html_tags)]
        /// Change to directory before executing (like git -C <path>, can be repeated)
        #[arg(short = 'C', action = clap::ArgAction::Append)]
        directory: Vec<String>,

        /// Git configuration override (like git -c key=value, can be repeated)
        #[arg(short = 'c', action = clap::ArgAction::Append)]
        config_override: Vec<String>,

        /// Set the path to the .git directory
        #[arg(long = "git-dir")]
        git_dir: Option<String>,

        /// Set the path to the working tree
        #[arg(long = "work-tree")]
        work_tree: Option<String>,

        /// Disable pager (like git --no-pager)
        #[arg(long = "no-pager")]
        no_pager: bool,

        /// Skip optional locks (like git --no-optional-locks)
        #[arg(long = "no-optional-locks")]
        no_optional_locks: bool,

        /// Treat repository as bare (like git --bare)
        #[arg(long)]
        bare: bool,

        /// Treat pathspecs literally (like git --literal-pathspecs)
        #[arg(long = "literal-pathspecs")]
        literal_pathspecs: bool,

        #[command(subcommand)]
        command: GitCommands,
    },

    /// GitHub CLI (gh) commands with token-optimized output
    Gh {
        /// Subcommand: pr, issue, run, repo
        subcommand: String,
        /// Additional arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// GitLab CLI (glab) commands with token-optimized output
    Glab {
        /// Target repository (owner/repo), passed as glab -R flag
        #[arg(short = 'R', long = "repo")]
        repo: Option<String>,
        /// Target group, passed as glab -g flag
        #[arg(short = 'g', long = "group")]
        group: Option<String>,
        /// Subcommand: mr, issue, ci, pipeline, api
        subcommand: String,
        /// Additional arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// AWS CLI with compact output (force JSON, compress)
    Aws {
        /// AWS service subcommand (e.g., sts, s3, ec2, ecs, rds, cloudformation)
        subcommand: String,
        /// Additional arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// PostgreSQL client with compact output (strip borders, compress tables)
    Psql {
        /// psql arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// pnpm commands with ultra-compact output
    Pnpm {
        /// pnpm filter arguments (can be repeated: --filter @app1 --filter @app2)
        #[arg(long, short = 'F')]
        filter: Vec<String>,

        /// Recursive across workspace packages (pnpm -r)
        #[arg(long, short = 'r')]
        recursive: bool,

        /// Run in the workspace root (pnpm -w)
        #[arg(long = "workspace-root", short = 'w')]
        workspace_root: bool,

        #[command(subcommand)]
        command: PnpmCommands,
    },

    /// Run command and show only errors/warnings
    Err {
        /// Execute one quoted command string with this shell instead of direct argv execution
        #[arg(long, value_name = "SHELL")]
        shell: Option<String>,
        /// Command to run
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        command: Vec<String>,
    },

    /// Run tests and show only failures
    Test {
        /// Execute one quoted command string with this shell instead of direct argv execution
        #[arg(long, value_name = "SHELL")]
        shell: Option<String>,
        /// Test command (e.g. cargo test)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },

    /// Show JSON (compact values by default, or keys-only with --keys-only)
    Json {
        /// JSON file
        file: PathBuf,
        /// Max depth
        #[arg(short, long, default_value = "5")]
        depth: usize,
        /// Show keys only (strip all values, show structure)
        #[arg(long)]
        keys_only: bool,
    },

    /// Summarize project dependencies
    Deps {
        /// Project path
        #[arg(default_value = ".")]
        path: PathBuf,
    },

    /// Show environment variables (filtered)
    Env {
        /// Filter by name (e.g. PATH, AWS)
        #[arg(short, long)]
        filter: Option<String>,
    },

    /// Find files with compact tree output (accepts native find flags like -name, -type)
    Find {
        /// All find arguments (supports both RTK and native find syntax)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Ultra-condensed diff (only changed lines)
    ///
    /// Comparing two files exits 0 if identical, 1 if different, and 2 on a
    /// file-read error. A single file operand is a usage error (exit 2), not a
    /// diff to condense; `-` reads a piped diff from stdin. Non-UTF-8 files are
    /// compared byte for byte.
    Diff {
        /// First file or - for stdin (unified diff)
        file1: PathBuf,
        /// Second file (omit only when the first is - for stdin)
        file2: Option<PathBuf>,
    },

    /// Filter and deduplicate log output
    Log {
        /// Log file (omit for stdin)
        file: Option<PathBuf>,
    },

    /// .NET commands with compact output (build/test/restore/format)
    Dotnet {
        #[command(subcommand)]
        command: DotnetCommands,
    },

    /// Docker commands with compact output
    Docker {
        #[command(subcommand)]
        command: DockerCommands,
    },

    /// Kubectl commands with compact output
    Kubectl {
        #[command(flatten)]
        global: KubectlGlobalArgs,
        #[command(subcommand)]
        command: KubectlCommands,
    },

    /// OpenShift CLI (oc) commands with compact output
    Oc {
        #[command(subcommand)]
        command: OcCommands,
    },

    /// Run command and show heuristic summary
    Summary {
        /// Execute one quoted command string with this shell instead of direct argv execution
        #[arg(long, value_name = "SHELL")]
        shell: Option<String>,
        /// Command to run and summarize
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        command: Vec<String>,
    },

    /// Compact grep - strips whitespace, truncates, groups by file
    Grep {
        // rtk's own options here are long-only: a short form shadows the native
        // grep/rg flag of the same letter and captures it before it can reach
        // src/cmds/system/search.rs, the shared filter behind `rtk grep` and
        // `rtk rg`.
        /// Max line length
        // No short: `-l` is grep's --files-with-matches. Bound to a `usize` it
        // accepted numeric patterns -- `rtk grep -l 8080 a.txt b.txt` set
        // max_len=8080, took a.txt as the pattern, and returned empty output
        // with no error.
        #[arg(long, default_value = "80")]
        max_len: usize,
        /// Max results to show
        // No short: `-m` is GNU grep's --max-count (stop after N matches per
        // file). Deriving it to RTK's --max (a display cap) silently swallowed
        // `-m N` so grep never saw the real --max-count. Without the short, `-m`
        // flows to extra_args and is forwarded verbatim to grep/rg, which applies
        // genuine --max-count while RTK still compacts (matches how `rtk rg -m`
        // already behaves). --max keeps its long form.
        #[arg(long, default_value = "200")]
        max: usize,
        /// Show only match context (not full line)
        #[arg(long)]
        context_only: bool,
        // No --file-type: `-t TYPE` is rg's type filter and the option never
        // reached the engine, so `rtk rg -t rust` filters by type while
        // `rtk grep -t rust` surfaces grep's own error.
        /// Pattern, path, and any grep/rg flags (e.g. -v, -i, -A 3, --glob, --version)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra_args: Vec<String>,
    },

    /// Compact ripgrep - runs rg natively, same output filter as grep
    Rg {
        /// Pattern, path, and any rg flags (e.g. -v, -i, -t rust, --glob)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra_args: Vec<String>,
    },

    /// Compact ast-grep - runs ast-grep natively, groups matches by file
    AstGrep {
        /// ast-grep subcommand, pattern, path, and any flags (e.g. run -p '$$$', --json)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra_args: Vec<String>,
    },

    /// Initialize rtk instructions for assistant CLI usage
    Init {
        /// Add to global assistant config directory instead of local project file
        #[arg(short, long)]
        global: bool,

        /// Install OpenCode plugin (in addition to Claude Code)
        #[arg(long)]
        opencode: bool,

        /// Initialize for Gemini CLI instead of Claude Code
        #[arg(long)]
        gemini: bool,

        /// Target agent to install hooks for (default: claude)
        #[arg(long, value_enum)]
        agent: Option<AgentTarget>,

        /// Show current configuration
        #[arg(long)]
        show: bool,

        /// Inject full instructions into CLAUDE.md (legacy mode)
        #[arg(long = "claude-md", group = "mode")]
        claude_md: bool,

        /// Hook only, no RTK.md
        #[arg(long = "hook-only", group = "mode")]
        hook_only: bool,

        /// Apply supported init changes without prompting
        #[arg(long = "auto-patch", group = "patch")]
        auto_patch: bool,

        /// Skip optional init prompts and leave protected content unchanged
        #[arg(long = "no-patch", group = "patch")]
        no_patch: bool,

        /// Trust and enable detected custom filters without prompting
        #[arg(long = "trust-filters", group = "trust")]
        trust_filters: bool,

        /// Leave detected custom filters disabled without prompting
        #[arg(long = "no-trust-filters", group = "trust")]
        no_trust_filters: bool,

        /// Remove RTK artifacts for the selected assistant mode
        #[arg(long)]
        uninstall: bool,

        /// Target Codex CLI (uses PreToolUse hook + AGENTS.md + RTK.md)
        #[arg(long)]
        codex: bool,

        /// Install GitHub Copilot integration (VS Code + CLI)
        #[arg(long)]
        copilot: bool,
        /// Preview changes without writing any files (combine with -v to show content)
        #[arg(long = "dry-run", conflicts_with = "show")]
        dry_run: bool,
    },

    /// Download with compact output (strips progress bars)
    Wget {
        /// URL to download
        url: String,
        /// Output file (-O - for stdout)
        #[arg(short = 'O', long = "output-document", allow_hyphen_values = true)]
        output: Option<String>,
        /// Additional wget arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Word/line/byte count with compact output (strips paths and padding)
    Wc {
        /// Arguments passed to wc (files, flags like -l, -w, -c)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Show token savings summary and history
    Gain(Box<GainArgs>),

    #[cfg(feature = "engine")]
    /// Inspect, validate, and test the compression pipeline
    Pipeline {
        #[command(subcommand)]
        command: Box<PipelineCommands>,
    },

    #[cfg(feature = "engine")]
    /// List registered compression methods and their contracts
    Methods {
        #[command(subcommand)]
        command: Box<MethodsCommands>,
    },

    #[cfg(feature = "engine")]
    /// Author, list, and build your own pipeline methods (Rust plugins)
    Plugins {
        #[command(subcommand)]
        command: PluginsCommands,
    },

    #[cfg(feature = "engine")]
    /// List configured delegation tasks and their bindings
    Tasks {
        #[command(subcommand)]
        command: Box<TasksCommands>,
    },

    /// Claude Code economics: spending (ccusage) vs savings (rtk) analysis
    CcEconomics {
        /// Show detailed daily breakdown
        #[arg(short, long)]
        daily: bool,
        /// Show weekly breakdown
        #[arg(short, long)]
        weekly: bool,
        /// Show monthly breakdown
        #[arg(short, long)]
        monthly: bool,
        /// Show all time breakdowns (daily + weekly + monthly)
        #[arg(short, long)]
        all: bool,
        /// Output format: text, json, csv
        #[arg(short, long, default_value = "text")]
        format: String,
    },

    /// Show or modify configuration
    Config {
        /// Create default config file
        #[arg(long)]
        create: bool,
        #[command(subcommand)]
        action: Option<ConfigAction>,
    },

    /// Jest commands with compact output
    Jest {
        /// Additional jest arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Vitest commands with compact output
    Vitest {
        /// Additional vitest arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// CTest with compact output
    Ctest {
        /// Additional ctest arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Prisma commands with compact output (no ASCII art)
    Prisma {
        #[command(subcommand)]
        command: PrismaCommands,
    },

    /// TypeScript compiler with grouped error output
    Tsc {
        /// TypeScript compiler arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Angular build with compact tables; other commands pass through
    #[command(disable_help_flag = true, disable_version_flag = true)]
    Ng {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Next.js build with compact output
    Next {
        /// Next.js build arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Nix search with compact output. Every other nix command passes through.
    Nix {
        /// Arguments passed to nix
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// ESLint with grouped rule violations
    Lint {
        /// Linter arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Prettier format checker with compact output
    Prettier {
        /// Prettier arguments (e.g., --check, --write)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Universal format checker (prettier, black, ruff format)
    Format {
        /// Formatter arguments (auto-detects formatter from project files)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Playwright E2E tests with compact output
    Playwright {
        /// Playwright arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Cargo commands with compact output
    Cargo {
        /// Cargo arguments, including toolchain selectors and global options
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },

    /// npm run with filtered output (strip boilerplate)
    Npm {
        /// npm run arguments (script name + options)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// npx with intelligent routing (tsc, eslint, prisma -> specialized filters)
    Npx {
        /// npx arguments (command + options)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Bun runtime commands with compact output
    Bun {
        #[command(subcommand)]
        command: BunCommands,
    },

    /// bunx with passthrough + auto-filter
    Bunx {
        /// bunx arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Curl with auto-JSON detection and schema output
    Curl {
        /// Curl arguments (URL + options)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Discover missed RTK savings from Claude Code history
    Discover {
        /// Filter by project path (substring match; case-insensitive on Windows)
        #[arg(short, long)]
        project: Option<String>,
        /// Max commands per section
        #[arg(short, long, default_value = "15")]
        limit: usize,
        /// Scan all projects (default: current project only)
        #[arg(short, long)]
        all: bool,
        /// Limit to sessions from last N days
        #[arg(short, long, default_value = "30")]
        since: u64,
        /// Output format: text, json
        #[arg(short, long, default_value = "text")]
        format: String,
    },

    /// Show RTK adoption across Claude Code sessions
    Session {},

    /// Manage telemetry consent and data (RGPD/GDPR)
    Telemetry {
        #[command(subcommand)]
        command: core::telemetry_cmd::TelemetrySubcommand,
    },

    /// Transparent LLM proxy: run rtk-proxy and point AI agents at it
    LlmProxy {
        #[command(subcommand)]
        command: Box<llm_proxy::LlmProxySubcommand>,
    },

    /// Learn CLI corrections from Claude Code error history
    Learn {
        /// Filter by project path (substring match; case-insensitive on Windows)
        #[arg(short, long)]
        project: Option<String>,
        /// Scan all projects (default: current project only)
        #[arg(short, long)]
        all: bool,
        /// Limit to sessions from last N days
        #[arg(short, long, default_value = "30")]
        since: u64,
        /// Output format: text, json
        #[arg(short, long, default_value = "text")]
        format: String,
        /// Generate .claude/rules/cli-corrections.md file
        #[arg(short, long)]
        write_rules: bool,
        /// Minimum confidence threshold (0.0-1.0)
        #[arg(long, default_value = "0.6")]
        min_confidence: f64,
        /// Minimum occurrences to include in report
        #[arg(long, default_value = "1")]
        min_occurrences: usize,
    },

    /// Execute argv directly, or a command string through an explicit shell
    Run {
        /// Command string to execute through a shell
        #[arg(short = 'c', long = "command", conflicts_with = "args")]
        command: Option<String>,
        /// Shell used with -c (defaults to sh on Unix and cmd on Windows)
        #[arg(
            long,
            value_name = "SHELL",
            requires = "command",
            conflicts_with = "args"
        )]
        shell: Option<String>,
        /// Program and literal arguments for direct execution (alternative to -c)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Execute command without filtering but track usage
    ///
    /// `rtk proxy` is a deprecated alias for this command, kept so agent
    /// instructions written before the rename keep working. It behaves
    /// identically and emits no deprecation notice.
    #[command(alias = "proxy")]
    Bypass {
        /// Command and arguments to execute
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },

    /// Recall output a filter elided, by content hash
    Recall {
        /// Hash from a recovery hint (a unique prefix is enough)
        hash: Option<String>,
        /// Return the complete output, not just the missed part
        #[arg(long)]
        full: bool,
        /// Start from this 1-based line of the full output
        #[arg(long)]
        from: Option<usize>,
        /// Return only the first N lines of the full output
        #[arg(long, conflicts_with = "from")]
        lines: Option<usize>,
        /// Filter recalled lines by regex
        #[arg(long)]
        grep: Option<String>,
        /// List stored entries
        #[arg(long)]
        list: bool,
    },

    /// Read stdin, apply filter, print filtered output (Unix pipe mode)
    Pipe {
        /// Filter name (cargo-test, pytest, phpunit, phpstan, pint, grep, find, git-log, etc.)
        #[arg(short, long)]
        filter: Option<String>,

        /// Pass stdin through without filtering
        #[arg(long)]
        passthrough: bool,
    },

    /// Trust project-local TOML filters in current directory
    Trust {
        /// List all trusted filter files
        #[arg(long)]
        list: bool,
        /// Trust without prompting (for non-interactive use)
        #[arg(long, short = 'y')]
        yes: bool,
    },

    /// Revoke trust for project-local TOML filters
    Untrust,

    /// Verify hook integrity and run TOML filter inline tests
    Verify {
        /// Run tests only for this filter name
        #[arg(long)]
        filter: Option<String>,
        /// Fail if any filter has no inline tests (CI mode)
        #[arg(long)]
        require_all: bool,
    },

    /// Ruff linter/formatter with compact output
    Ruff {
        /// Ruff arguments (e.g., check, format --check)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// SQLFluff SQL linter with compact output
    Sqlfluff {
        /// SQLFluff arguments (e.g., lint models/, fix models/staging/)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Pytest test runner with compact output
    Pytest {
        /// Pytest arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Mypy type checker with grouped error output
    Mypy {
        /// Mypy arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// PHP command runner with compact output for artisan and syntax checks
    Php {
        /// PHP arguments (e.g., artisan about, -l app/Http/Controller.php)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// PHPUnit test runner with compact output
    Phpunit {
        /// PHPUnit arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// PHPStan analyzer with compact output
    Phpstan {
        /// PHPStan arguments (e.g., analyse src/)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Pest test runner with compact output
    Pest {
        /// Pest arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// ParaTest parallel test runner with compact output
    Paratest {
        /// ParaTest arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// EasyCodingStandard (ECS) code style fixer with compact output
    Ecs {
        /// ECS arguments (e.g., check src/, --fix)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Laravel Pint (PHP-CS-Fixer) code style fixer with compact output
    Pint {
        /// Pint arguments (e.g., --test, app/)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// PHP run-tests.php (.phpt) with compact summary and failure diffs
    Phpt {
        /// Arguments forwarded to `php run-tests.php` (e.g., Zend/tests/, -q)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Rake/Rails test with compact Minitest output (Ruby)
    Rake {
        /// Rake arguments (e.g., test, test TEST=path/to/test.rb)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// RuboCop linter with compact output (Ruby)
    Rubocop {
        /// RuboCop arguments (e.g., --auto-correct, -A)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// RSpec test runner with compact output (Rails/Ruby)
    Rspec {
        /// RSpec arguments (e.g., spec/models, --tag focus)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Pip package manager with compact output (auto-detects uv)
    Pip {
        /// Pip arguments (e.g., list, outdated, install)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// uv run with compact output while preserving uv-managed environment semantics
    Uv {
        /// uv arguments (e.g., run pytest, run --project backend python script.py)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Deno runtime commands with compact output
    Deno {
        #[command(subcommand)]
        command: DenoCommands,
    },

    /// Go commands with compact output
    Go {
        #[command(subcommand)]
        command: GoCommands,
    },

    /// SBT (Scala Build Tool) commands with compact output
    Sbt {
        #[command(subcommand)]
        command: SbtCommands,
    },

    /// Graphite (gt) stacked PR commands with compact output
    Gt {
        #[command(subcommand)]
        command: GtCommands,
    },

    /// golangci-lint wrapper with compact `run` support and passthrough for other invocations
    #[command(name = "golangci-lint")]
    GolangciLint {
        /// Additional golangci-lint arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Android Gradle wrapper with compact output (build, test, lint)
    #[command(name = "gradlew")]
    Gradlew {
        /// Gradle tasks and arguments (e.g., assembleDebug, testDebugUnitTest, lint, --info)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Apache Maven wrapper with compact output (test, integration-test, compile, package, install, verify, deploy)
    #[command(name = "mvn")]
    Mvn {
        /// Maven goals and arguments (e.g., clean install, -DskipTests test, -X)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Maven Daemon (mvnd) with compact output — same filters as `rtk mvn`
    #[command(name = "mvnd")]
    Mvnd {
        /// Maven goals and arguments (e.g., clean install, -DskipTests test, -X)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Show hook rewrite audit metrics (requires RTK_HOOK_AUDIT=1)
    #[command(name = "hook-audit")]
    HookAudit {
        /// Show entries from last N days (0 = all time)
        #[arg(short, long, default_value = "7")]
        since: u64,
    },

    /// Rewrite a raw command to its RTK equivalent (single source of truth for hooks)
    ///
    /// Exit codes (a hook must handle all four). The rules are Claude Code's
    /// permission rules, checked against every command in a chain.
    ///
    /// 0 - rewrite printed, allow rules cover every command: the hook may
    /// auto-allow it. RTK_REWRITE_HOST=openclaw, for a delegate that gates
    /// commands itself, turns every 3 but an ask rule's into 0, so a hook that
    /// auto-allows on 0 runs rtk with that variable unset.
    ///
    /// 1 - nothing printed, no rewrite (no RTK equivalent, nothing left to
    /// rewrite, a command excluded in config, a construct RTK does not
    /// rewrite such as `$(...)` or a file redirect, a deny rule matched
    /// inside a shell wrapper's script, or an ask seen only once a line
    /// continuation is joined): run the command unchanged.
    ///
    /// 2 - a deny matched (checked before anything else). Nothing printed: a
    /// deny rule, defer to the agent's own deny. A message printed: an rtk
    /// pipeline rule denied or routed the command, block it with that message.
    ///
    /// 3 - rewrite printed, an ask rule matched or allow rules do not cover
    /// every command, including when there are no rules at all: use the
    /// rewrite and defer approval to the host.
    ///
    /// Compare the rewrite with the original: a command already in RTK form can
    /// come back as itself under 0 or 3.
    ///
    /// Exit 3 is still a rewrite, so `REWRITTEN=$(rtk rewrite -- "$CMD") || exit 0` drops it.
    ///
    /// See hooks/claude/rtk-rewrite.sh in the RTK repository for reference handling.
    Rewrite {
        /// Raw command to rewrite (e.g. "git status", "cargo test && git push")
        /// Accepts multiple args: `rtk rewrite ls -al` is equivalent to `rtk rewrite "ls -al"`
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Hook processors for LLM CLI tools (Gemini CLI, Copilot, etc.)
    Hook {
        #[command(subcommand)]
        command: HookCommands,
    },
}

#[derive(Debug, Subcommand)]
enum PipelineCommands {
    /// Print the resolved pipeline (or a built-in literal: rtk:default, rtk:posthook, ...)
    Show {
        /// Built-in pipeline name to print verbatim
        name: Option<String>,
    },
    /// Validate every pipeline file; exits non-zero on errors
    Validate,
    /// Explain what fires for a given agent/tool/format and why
    Explain {
        /// Agent to explain for (claude-code, cursor, cline, ...)
        #[arg(long, default_value = "claude-code")]
        agent: String,
        /// Tool name (Bash, Read, Grep, WebFetch, ...) [default: Bash, or Read with --file]
        #[arg(long)]
        tool: Option<String>,
        /// File path, for the before_tool.read conditions (file_lines, extension, ...)
        #[arg(long)]
        file: Option<std::path::PathBuf>,
        /// With --file: simulate a ranged read (offset/limit given) rather than a whole-file read
        #[arg(long)]
        ranged: bool,
        /// Content format (term, json, web, matches, lockfile)
        #[arg(long)]
        format: Option<String>,
        /// Command line, for command_* conditions
        #[arg(long)]
        command: Option<String>,
        /// Explain the most recent decision from the log instead
        #[arg(long)]
        last: bool,
    },
    /// Check every loaded pipeline file: parse, resolve, validate
    Test,
    /// Run the resolved chain over a local file and report before/after tokens
    Bench {
        /// File to run through the pipeline
        file: std::path::PathBuf,
    },
    /// Show the last recorded pipeline load problem, if any
    Status,
    /// Share a pipeline: a clean card in the terminal, markdown when piped or with --md
    Share {
        #[command(subcommand)]
        action: Option<ShareCommands>,
        /// Pipeline to share (a built-in name or your active pipeline's name) [default: the active pipeline]
        name: Option<String>,
        /// Print the paste-ready markdown card even on a terminal
        #[arg(long)]
        md: bool,
        /// Publish the card as a public GitHub gist (needs the `gh` CLI) and print the install URL
        #[arg(long)]
        gist: bool,
        /// Publish even if the pre-flight scan flags possible secrets or private paths
        #[arg(long)]
        force: bool,
    },
    /// Adopt a shared pipeline: validate it, install it, and report what it needs
    Add {
        /// A file path, `github:<owner>/<repo>`, an http(s) URL, or `-` for stdin
        source: String,
        /// Name to install under [default: the pipeline's own name, or the file stem]
        #[arg(long)]
        name: Option<String>,
        /// Replace an already-installed pipeline of the same name
        #[arg(long)]
        force: bool,
        /// Install into the shadow slot: measured on your sessions, applied to nothing
        #[arg(long)]
        shadow: bool,
    },
    /// Promote a shadow-installed pipeline to live, or --discard it
    Promote {
        /// Pipeline name (see `rtk pipeline add` with `try silently`)
        name: String,
        /// Delete the shadow install instead of promoting it
        #[arg(long)]
        discard: bool,
        /// Promote without the interactive confirmation
        #[arg(long)]
        force: bool,
    },
    /// Find shared pipelines on GitHub (topic rtk-pipeline; stars are the leaderboard)
    Search {
        /// Free-text filter added to the topic search
        query: Option<String>,
    },
    /// Shadow-evaluate an installed pipeline on your live sessions (changes nothing)
    Eval {
        /// Installed pipeline name (see `rtk pipeline add`)
        name: String,
        /// Start collecting measurements for this candidate
        #[arg(long, conflicts_with = "stop")]
        start: bool,
        /// Stop collecting
        #[arg(long)]
        stop: bool,
    },
    /// The opt-in decision log: decisions and commands, never content
    Log {
        #[command(subcommand)]
        action: PipelineLogCommands,
    },
}

#[derive(Debug, Subcommand)]
enum ShareCommands {
    /// Publish this pipeline publicly — interactive: GitHub repo (recommended) or gist
    Publish {
        /// Pipeline to publish [default: the active pipeline]
        name: Option<String>,
        /// Publish even if the pre-flight scan flags possible secrets or private paths
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Subcommand)]
enum PipelineLogCommands {
    /// Enable the decision log
    On,
    /// Disable the decision log
    Off,
    /// Print the most recent entries
    Tail {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Print entries, optionally filtered by rule name
    Show {
        #[arg(long)]
        rule: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
}

#[derive(Debug, Subcommand)]
enum MethodsCommands {
    /// List every registered method with its MethodInfo contract
    List,
}

#[cfg(feature = "engine")]
#[derive(Debug, Subcommand)]
enum PluginsCommands {
    /// Scaffold a new plugin method crate in ~/.config/rtk/plugins/
    New {
        /// Method name (kebab-case), e.g. squeeze-blank
        name: String,
    },
    /// List scaffolded plugin crates and methods linked into this binary
    List,
    /// Build a custom rtk with your plugin methods linked in, and install it
    Build,
}

#[derive(Debug, Subcommand)]
enum TasksCommands {
    /// List every configured task with its kind and upstream
    List,
}

#[derive(Debug, Subcommand)]
enum HookCommands {
    /// Process Claude Code PreToolUse hook (reads JSON from stdin)
    Claude,
    /// Process Trae PreToolUse hook (reads JSON from stdin)
    Trae,
    /// Process Codex CLI PreToolUse hook (reads JSON from stdin)
    Codex,
    /// Process Cursor Agent hook (reads JSON from stdin)
    Cursor,
    /// Process Gemini CLI BeforeTool hook (reads JSON from stdin)
    Gemini,
    /// Process Copilot preToolUse hook (VS Code + Copilot CLI, reads JSON from stdin)
    Copilot,
    /// Process Factory Droid PreToolUse hook (reads JSON from stdin)
    Droid,
    /// Process Google Antigravity PreToolUse hook (reads JSON from stdin)
    Antigravity,
    /// Process Mistral Vibe CLI pre_tool hook (reads JSON from stdin)
    Vibe,
    /// Answer for OpenCode's plugin: the rewrite as JSON, or `{}` when
    /// rewriting would change what OpenCode's own permission rules decide
    Opencode {
        /// Active OpenCode agent, when its rules scope permissions by one
        #[arg(long)]
        agent: Option<String>,
        /// Raw command to judge and rewrite
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Check how a command would be rewritten by the hook engine (dry-run)
    Check {
        /// Target agent
        #[arg(long, default_value = "claude")]
        agent: String,
        /// Command to check
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
enum GitCommands {
    /// Condensed diff output
    Diff {
        /// Git arguments (supports all git diff flags like --stat, --cached, etc)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// One-line commit history
    Log {
        /// Git arguments (supports all git log flags like --oneline, --graph, --all)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Compact status (supports all git status flags)
    Status {
        /// Git arguments (supports all git status flags like --porcelain, --short, -s)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Compact show (commit summary + stat + compacted diff)
    Show {
        /// Git arguments (supports all git show flags)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Add files → "ok"
    Add {
        /// Files and flags to add (supports all git add flags like -A, -p, --all, etc)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Commit → "ok \<hash\>"
    Commit {
        /// Git commit arguments (supports -a, -m, --amend, --allow-empty, etc)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Checkout branch or restore paths → "ok"
    Checkout {
        /// Git checkout arguments (supports -b, branch names, refs, -- paths)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Push → "ok \<branch\>"
    Push {
        /// Git push arguments (supports -u, remote, branch, etc.)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Pull → "ok \<stats\>"
    Pull {
        /// Git pull arguments (supports --rebase, remote, branch, etc.)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Compact branch listing (current/local/remote)
    Branch {
        /// Git branch arguments (supports -d, -D, -m, etc.)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Fetch → "ok fetched (N new refs)"
    Fetch {
        /// Git fetch arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Stash management (list, show, pop, apply, drop)
    Stash {
        /// Subcommand: list, show, pop, apply, drop, push
        subcommand: Option<String>,
        /// Additional arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Compact worktree listing
    Worktree {
        /// Git worktree arguments (add, remove, prune, or empty for list)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// List tree entries; plain path lists are folded by directory
    LsTree {
        /// Git ls-tree arguments (tree-ish, paths, flags)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Passthrough: runs any unsupported git subcommand directly
    #[command(external_subcommand)]
    Other(Vec<OsString>),
}

#[derive(Debug, Subcommand)]
enum PnpmCommands {
    /// List installed packages (ultra-dense)
    List {
        /// Depth level (default: 0)
        #[arg(short, long, default_value = "0")]
        depth: usize,
        /// Additional pnpm arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Show outdated packages (condensed: "pkg: old → new")
    Outdated {
        /// Additional pnpm arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Install packages (filter progress bars)
    Install {
        /// Additional pnpm arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Typecheck (delegates to tsc filter)
    Typecheck {
        /// Additional typecheck arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Passthrough: runs any unsupported pnpm subcommand directly
    #[command(external_subcommand)]
    Other(Vec<OsString>),
}

#[derive(Debug, Subcommand)]
enum DockerCommands {
    /// List running containers
    Ps {
        #[arg(short = 'a', long)]
        all: bool,
    },
    /// List images
    Images,
    /// Show container logs (deduplicated)
    Logs { container: String },
    /// Docker Compose commands with compact output
    Compose {
        #[command(subcommand)]
        command: ComposeCommands,
    },
    /// Passthrough: runs any unsupported docker subcommand directly
    #[command(external_subcommand)]
    Other(Vec<OsString>),
}

#[derive(Debug, Subcommand)]
enum ComposeCommands {
    /// List compose services (compact)
    Ps {
        #[arg(short = 'a', long)]
        all: bool,
    },
    /// Show compose logs (deduplicated)
    Logs {
        /// Optional service name
        service: Option<String>,
        /// Number of log lines to fetch
        #[arg(long, default_value_t = 100)]
        tail: u32,
    },
    /// Build compose services (summary)
    Build {
        /// Optional service name
        service: Option<String>,
    },
    /// Passthrough: runs any unsupported compose subcommand directly
    #[command(external_subcommand)]
    Other(Vec<OsString>),
}

#[derive(Args, Clone, Debug)]
struct KubectlGlobalArgs {
    /// The name of the kubeconfig context to use
    #[arg(long, global = true)]
    context: Option<String>,
    /// Path to the kubeconfig file
    #[arg(long, global = true)]
    kubeconfig: Option<String>,
    /// Namespace scope for this request
    #[arg(short, long, global = true)]
    namespace: Option<String>,
    /// Username to impersonate
    #[arg(long = "as", global = true)]
    impersonate: Option<String>,
}

impl KubectlGlobalArgs {
    fn to_args(&self) -> Vec<String> {
        self.to_args_with(true)
    }

    fn to_args_with(&self, include_namespace: bool) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(ref ctx) = self.context {
            args.push("--context".to_string());
            args.push(ctx.clone());
        }
        if let Some(ref kc) = self.kubeconfig {
            args.push("--kubeconfig".to_string());
            args.push(kc.clone());
        }
        if include_namespace && let Some(ref ns) = self.namespace {
            args.push("-n".to_string());
            args.push(ns.clone());
        }
        if let Some(ref imp) = self.impersonate {
            args.push("--as".to_string());
            args.push(imp.clone());
        }
        args
    }
}

#[derive(Debug, Subcommand)]
enum KubectlCommands {
    /// Get Kubernetes resources (compact for pods/services)
    Get {
        /// kubectl get arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// List pods
    Pods {
        /// Label selector (e.g. -l app=web)
        #[arg(short = 'l', long)]
        selector: Option<String>,
        /// All namespaces
        #[arg(short = 'A', long = "all-namespaces", alias = "all")]
        all: bool,
        // An RTK-only alias, so the raw-exec fallback would run `kubectl pods` (#4198).
        /// Further arguments forwarded to `get pods`
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra: Vec<String>,
    },
    /// List services
    Services {
        /// Label selector (e.g. -l app=web)
        #[arg(short = 'l', long)]
        selector: Option<String>,
        /// All namespaces
        #[arg(short = 'A', long = "all-namespaces", alias = "all")]
        all: bool,
        /// Further arguments forwarded to `get services`
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra: Vec<String>,
    },
    /// Show pod logs (deduplicated)
    Logs {
        pod: String,
        #[arg(short, long)]
        container: Option<String>,
    },
    /// Passthrough: runs any unsupported kubectl subcommand directly
    #[command(external_subcommand)]
    Other(Vec<OsString>),
}

#[derive(Debug, Subcommand)]
enum OcCommands {
    /// Get OpenShift resources (compact for pods/services)
    Get {
        /// oc get arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// List pods
    Pods {
        #[arg(short, long)]
        namespace: Option<String>,
        /// All namespaces
        #[arg(short = 'A', long = "all-namespaces", alias = "all")]
        all: bool,
        // An RTK-only alias, so the raw-exec fallback would run `kubectl pods` (#4198).
        /// Further arguments forwarded to `get pods`
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra: Vec<String>,
    },
    /// List services
    Services {
        #[arg(short, long)]
        namespace: Option<String>,
        /// All namespaces
        #[arg(short = 'A', long = "all-namespaces", alias = "all")]
        all: bool,
        /// Further arguments forwarded to `get services`
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra: Vec<String>,
    },
    /// Show pod logs (deduplicated)
    Logs {
        pod: String,
        #[arg(short, long)]
        container: Option<String>,
    },
    /// Passthrough: runs any unsupported oc subcommand directly
    #[command(external_subcommand)]
    Other(Vec<OsString>),
}

#[derive(Debug, Subcommand)]
enum PrismaCommands {
    /// Generate Prisma Client (strip ASCII art)
    Generate {
        /// Additional prisma arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Manage migrations
    Migrate {
        #[command(subcommand)]
        command: PrismaMigrateCommands,
    },
    /// Push schema to database
    DbPush {
        /// Additional prisma arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
enum PrismaMigrateCommands {
    /// Create and apply migration
    Dev {
        /// Migration name
        #[arg(short, long)]
        name: Option<String>,
        /// Additional arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Check migration status
    Status {
        /// Additional arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Deploy migrations to production
    Deploy {
        /// Additional arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
enum DotnetCommands {
    /// Build with compact output
    Build {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Test with compact output
    Test {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Restore with compact output
    Restore {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Format with compact output
    Format {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Passthrough: runs any unsupported dotnet subcommand directly
    #[command(external_subcommand)]
    Other(Vec<OsString>),
}

#[derive(Debug, Subcommand)]
enum GoCommands {
    /// Run tests with compact output (90% token reduction via JSON streaming)
    Test {
        /// Additional go test arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Build with compact output (errors only)
    Build {
        /// Additional go build arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Vet with compact output
    Vet {
        /// Additional go vet arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Passthrough: runs any unsupported go subcommand directly
    #[command(external_subcommand)]
    Other(Vec<OsString>),
}

#[derive(Debug, Subcommand)]
enum ConfigAction {
    /// Show or set the recovery mode (sqlite | tee | disabled)
    Recall {
        /// New mode; omit to show the current one
        mode: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum SbtCommands {
    /// Run tests with compact output (90% token reduction via ScalaTest filtering)
    Test {
        /// Additional sbt test arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Compile with compact output (errors only)
    Compile {
        /// Additional sbt compile arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Run application with noise-stripped output
    Run {
        /// Additional sbt run arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Passthrough: runs any unsupported sbt subcommand directly
    #[command(external_subcommand)]
    Other(Vec<OsString>),
}

#[derive(Debug, Subcommand)]
enum BunCommands {
    /// Install packages (filter progress bars)
    Install {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Run scripts
    Run {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Build project (errors only)
    Build {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Test with compact output (failures only)
    Test {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Add packages
    Add {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Remove packages
    Remove {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Package manager commands (pm ls, etc.)
    Pm {
        #[command(subcommand)]
        command: BunPmCommands,
    },
    /// Execute a package binary (space form of bunx)
    X {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Passthrough: runs any unsupported bun subcommand directly
    #[command(external_subcommand)]
    Other(Vec<OsString>),
}

#[derive(Debug, Subcommand)]
enum BunPmCommands {
    /// List installed packages (compact output)
    Ls {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Passthrough: runs any other bun pm subcommand directly
    #[command(external_subcommand)]
    Other(Vec<OsString>),
}

#[derive(Debug, Subcommand)]
enum DenoCommands {
    /// Run a script
    Run {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Type-check without running
    Check {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Lint source files
    Lint {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Run tests (failures only)
    Test {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Run a task from deno.json
    Task {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Compile to standalone executable (errors only)
    Compile {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Install dependencies
    Install {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Passthrough
    #[command(external_subcommand)]
    Other(Vec<OsString>),
}

/// Route `bunx <tool>` and `bun x <tool>` to the matching tool filter,
/// falling back to the generic bunx runner for unrecognized tools.
fn run_bunx_tool(args: &[String], verbose: u8, skip_env: bool) -> Result<i32> {
    if args.is_empty() {
        anyhow::bail!("bunx requires a command argument");
    }
    match args[0].as_str() {
        "tsc" | "typescript" => tsc_cmd::run(Some("bunx"), &args[1..], verbose),
        "eslint" => lint_cmd::run(Some("bunx"), args, verbose),
        _ => bun_cmd::run_bunx(args, verbose, skip_env),
    }
}

/// `awareness.level` for `rtk init`. A malformed config.toml falls back to `default` with a
/// warning instead of silently installing the wrong awareness file.
fn configured_awareness_level() -> core::config::AwarenessLevel {
    match core::config::Config::load() {
        Ok(config) => config.awareness.level,
        Err(e) => {
            let reason = e.to_string();
            let first_line = reason.lines().next().unwrap_or("unreadable");
            eprintln!(
                "rtk: warning: could not read config.toml ({first_line}); using awareness.level = \"default\""
            );
            core::config::AwarenessLevel::default()
        }
    }
}

/// True when `cmd` hands its arguments to a native binary.
///
/// `has_subcommands` stands in for `external_subcommand`, which clap only infers inside
/// `Command::build`; `cheap_wrapper_test_matches_clap_built_tree` pins that equivalence.
fn forwards_to_native_tool(cmd: &clap::Command) -> bool {
    cmd.get_positionals().any(|a| a.is_trailing_var_arg_set()) || cmd.has_subcommands()
}

/// Gives a wrapper subcommand's `-h`, `--help`, `-V`, `--version` and `help` back to the
/// tool it wraps: `grep -h` is `--no-filename`, `git help log` is a real subcommand
/// (#4198). All three settings are global in clap, so one call covers the subtree.
fn release_meta_flags(cmd: clap::Command) -> clap::Command {
    if !forwards_to_native_tool(&cmd) {
        return cmd;
    }
    cmd.disable_help_flag(true)
        .disable_version_flag(true)
        .disable_help_subcommand(true)
}

/// The `Cli` clap command with every wrapper subcommand's meta flags released. RTK's own
/// meta-commands and the root keep theirs.
fn rtk_command() -> clap::Command {
    <Cli as clap::CommandFactory>::command().mut_subcommands(|sub| {
        if core::constants::RTK_META_COMMANDS.contains(&sub.get_name()) {
            sub
        } else {
            release_meta_flags(sub)
        }
    })
}

/// Single parse entry point; tests go through it so they assert what ships.
fn try_parse_cli_from<I, T>(args: I) -> Result<Cli, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let raw_args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let matches = rtk_command().try_get_matches_from(&raw_args)?;
    let mut cli = <Cli as clap::FromArgMatches>::from_arg_matches(&matches)?;
    if let Commands::Cargo { args } = &mut cli.command {
        // A flat trailing-args field preserves -- after its first argument, but clap
        // consumes a leading --. Restore that separator from the raw OS argv suffix.
        let start = raw_args.len() - args.len();
        if start > 0 && raw_args[start - 1] == "--" {
            args.insert(0, OsString::from("--"));
        }
    }
    Ok(cli)
}

fn run_fallback(parse_error: clap::Error) -> Result<i32> {
    use crate::core::utils::ChildArgExt;

    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let Some(args) = fallback_command_args(&raw_args) else {
        parse_error.exit();
    };

    // RTK meta-commands should never fall back to raw execution.
    // e.g. `rtk gain --badtypo` should show Clap's error, not try to run `gain` from $PATH.
    if core::constants::RTK_META_COMMANDS.contains(&args[0].as_str()) {
        parse_error.exit();
    }

    // Fallbacks execute tools too, including TOML filters and typed commands
    // whose native arguments clap rejects. Keep meta diagnostics above the gate.
    hooks::integrity::runtime_check()?;

    // Dynamic task subcommands: `rtk bulk-read ...` resolves from
    // the active pipeline before anything falls back to raw execution.
    #[cfg(feature = "engine")]
    if !core::pipeline_config::is_reserved_command_name(&args[0])
        && !core::toml_filter::command_matches_filter(&args.join(" "))
        && core::task_cmd::resolve_task(&args[0]).is_some()
    {
        let code = core::task_cmd::run_task(&args[0], &args[1..])?;
        return Ok(code);
    }
    #[cfg(feature = "engine")]
    if core::task_cmd::tasks_unavailable() {
        eprintln!(
            "rtk: pipeline files failed to load, so task commands are unavailable — `{}` runs as a raw command (see `rtk pipeline status`)",
            args[0]
        );
    }

    // `rtk <agent>`: launch a coding agent through the LLM proxy. Only agents
    // whose redirection is verified are in the table, so an agent that is not
    // there falls through to plain passthrough rather than launching
    // unproxied while looking routed.
    if let Some(agent) = llm_proxy::resolve_agent(&args[0]) {
        return llm_proxy::run_agent(agent, &args[1..]);
    }

    let raw_command = args.join(" ");
    let tracked_command = core::shell::display_command(&args);
    let error_message = core::utils::strip_ansi(&parse_error.to_string());

    // Start timer before execution to capture actual command runtime
    let timer = core::tracking::TimedExecution::start();

    // TOML filter lookup — bypass with RTK_NO_TOML=1
    // Use basename of args[0] so absolute paths (/usr/bin/make) still match "^make\b".
    let lookup_cmd = {
        let base = std::path::Path::new(&args[0])
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| args[0].clone());
        std::iter::once(base.as_str())
            .chain(args[1..].iter().map(|s| s.as_str()))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let toml_match = if core::toml_filter::toml_disabled() {
        None
    } else {
        core::toml_filter::find_matching_filter(&lookup_cmd)
    };

    if let Some(filter) = toml_match {
        // TOML match: capture stdout for filtering
        let result = if filter.filter_stderr {
            // Merge stderr into stdout so the filter can strip banners emitted by tools like liquibase
            core::utils::resolved_command(&args[0])
                .child_args(&args[1..])
                .stdin(std::process::Stdio::inherit())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped()) // captured for merging
                .output()
        } else {
            core::utils::resolved_command(&args[0])
                .child_args(&args[1..])
                .stdin(std::process::Stdio::inherit())
                .stdout(std::process::Stdio::piped()) // capture
                .stderr(std::process::Stdio::inherit()) // stderr always direct
                .output()
        };

        match result {
            Ok(output) => {
                let exit_code = core::utils::exit_code_from_output(&output, &raw_command);
                let stdout_raw = core::utils::decode_process_output(&output.stdout);
                let stderr_raw = core::utils::decode_process_output(&output.stderr);

                // Merge stderr into the text to filter when filter_stderr is enabled;
                // otherwise emit stderr directly so it is always visible.
                let combined_raw = if filter.filter_stderr {
                    format!("{}{}", stdout_raw, stderr_raw)
                } else {
                    stdout_raw.to_string()
                };
                let success = output.status.success();
                let (filtered, loss) =
                    core::toml_filter::apply_filter_with_info(filter, &combined_raw);
                let lossy = !matches!(loss, core::toml_filter::Lossiness::None);

                let hint = if !success {
                    core::tee::tee_and_hint(&combined_raw, &raw_command, exit_code)
                } else {
                    match &loss {
                        core::toml_filter::Lossiness::None => None,
                        core::toml_filter::Lossiness::Tail {
                            tee_payload,
                            tail_offset,
                        } => {
                            core::tee::force_tee_tail_hint(tee_payload, &raw_command, *tail_offset)
                        }
                        core::toml_filter::Lossiness::Whole => {
                            core::tee::force_tee_hint(&combined_raw, &raw_command)
                        }
                    }
                };

                // Never emit an unrecoverable truncation marker: fall back to full raw.
                let shown = if lossy && hint.is_none() {
                    core::runner::emit_guarded(&combined_raw, None, &combined_raw)
                } else {
                    core::runner::emit_guarded(&filtered, hint.as_deref(), &combined_raw)
                };

                timer.track(
                    &tracked_command,
                    &format!("rtk:toml {}", tracked_command),
                    &combined_raw,
                    &shown,
                );
                core::tracking::record_parse_failure_silent(&tracked_command, &error_message, true);

                Ok(exit_code)
            }
            Err(e) => {
                // Command not found — same behaviour as no-TOML path
                core::tracking::record_parse_failure_silent(
                    &tracked_command,
                    &error_message,
                    false,
                );
                eprintln!("[rtk: {}]", e);
                Ok(127)
            }
        }
    } else {
        // No TOML match: original passthrough behaviour (Stdio::inherit, streaming)
        let status = core::utils::resolved_command(&args[0])
            .child_args(&args[1..])
            .stdin(std::process::Stdio::inherit())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit())
            .status();

        match status {
            Ok(s) => {
                timer.track_passthrough(
                    &tracked_command,
                    &format!("rtk fallback: {}", tracked_command),
                );

                core::tracking::record_parse_failure_silent(&tracked_command, &error_message, true);

                Ok(core::utils::exit_code_from_status(&s, &raw_command))
            }
            Err(e) => {
                core::tracking::record_parse_failure_silent(
                    &tracked_command,
                    &error_message,
                    false,
                );
                // Command not found or other OS error — single message, no duplicate Clap error
                eprintln!("[rtk: {}]", e);
                Ok(127)
            }
        }
    }
}

fn fallback_command_args(args: &[String]) -> Option<Vec<String>> {
    // Derive the valueless root options from the same clap command used to parse Cli.
    // A removed flag must never silently turn a filtered command into raw passthrough.
    let command = rtk_command();
    let root_flags: Vec<_> = command
        .get_arguments()
        .filter(|arg| arg.get_index().is_none() && !arg.get_action().takes_values())
        .collect();

    let mut command_index = 0;
    while let Some(arg) = args.get(command_index) {
        let long_flag = arg
            .strip_prefix("--")
            .is_some_and(|name| root_flags.iter().any(|flag| flag.get_long() == Some(name)));
        let short_flags = arg.strip_prefix('-').is_some_and(|cluster| {
            !cluster.is_empty()
                && !cluster.starts_with('-')
                && cluster.chars().all(|short| {
                    root_flags
                        .iter()
                        .any(|flag| flag.get_short() == Some(short))
                })
        });
        if long_flag || short_flags {
            command_index += 1;
        } else {
            break;
        }
    }

    let command = args.get(command_index)?;
    if command.starts_with('-') {
        return None;
    }

    Some(args[command_index..].to_vec())
}

#[derive(Debug, Subcommand)]
enum GtCommands {
    /// Compact stack log output
    Log {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Compact submit output
    Submit {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Compact sync output
    Sync {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Compact restack output
    Restack {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Compact create output
    Create {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Branch info and management
    Branch {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Passthrough: git-passthrough detection or direct gt execution
    #[command(external_subcommand)]
    Other(Vec<OsString>),
}

/// Split a string into shell-like tokens, respecting single and double quotes.
/// e.g. `git log --format="%H %s"` → ["git", "log", "--format=%H %s"]
fn shell_split(input: &str) -> Vec<String> {
    discover::lexer::shell_split(input)
}

/// The tracked command for `rtk proxy`: the program word is quoted like its
/// arguments, so the row matches what the fallback records for the same argv.
fn proxy_label(cmd_name: &str, cmd_args: &[String]) -> String {
    let words: Vec<&str> = std::iter::once(cmd_name)
        .chain(cmd_args.iter().map(String::as_str))
        .collect();
    core::shell::display_command(&words)
}

/// `pods` and `services` are RTK's own aliases for `get pods`/`get services`.
enum K8sAlias {
    /// Forward to the aliased subcommand and filter as usual.
    Filtered(Vec<String>),
    /// Run what the caller typed, unfiltered. `extra` exists so a usage request reaches the
    /// tool; anything else would land on a `get` RTK has pinned to `-o json`, where `-o wide`
    /// fights the parser. Those stay what they were before the field existed: the literal
    /// `kubectl pods …`, which the tool answers itself.
    Raw(Vec<OsString>),
}

#[cfg(test)]
impl K8sAlias {
    fn filtered_args(self) -> Vec<String> {
        match self {
            K8sAlias::Filtered(args) => args,
            K8sAlias::Raw(argv) => panic!("expected a filtered run, got {argv:?}"),
        }
    }
}

fn build_k8s_namespace_args(
    alias: &str,
    namespace: Option<String>,
    all: bool,
    extra: Vec<String>,
) -> K8sAlias {
    let extra = core::args_utils::restore_double_dash(&extra);
    if !extra.is_empty() && !core::runner::requests_help_args("kubectl", &extra) {
        let mut raw = vec![OsString::from(alias)];
        raw.extend(extra.iter().map(OsString::from));
        return K8sAlias::Raw(raw);
    }
    let mut args = Vec::new();
    if all {
        args.push("-A".to_string());
    } else if let Some(n) = namespace {
        args.push("-n".to_string());
        args.push(n);
    }
    args.extend(extra);
    K8sAlias::Filtered(args)
}

fn build_k8s_logs_args(pod: String, container: Option<String>) -> Vec<String> {
    let mut args = vec![pod];
    if let Some(cont) = container {
        args.push("-c".to_string());
        args.push(cont);
    }
    args
}

fn build_kubectl_alias_args(
    alias: &str,
    global: &KubectlGlobalArgs,
    selector: Option<String>,
    all: bool,
    extra: Vec<String>,
) -> K8sAlias {
    let extra = match build_k8s_namespace_args(alias, None, false, extra) {
        K8sAlias::Filtered(args) => args,
        K8sAlias::Raw(args) => return K8sAlias::Raw(build_kubectl_passthrough_args(global, args)),
    };
    let mut args = global.to_args_with(!all);
    if let Some(selector) = selector {
        args.push("-l".to_string());
        args.push(selector);
    }
    if all {
        args.push("-A".to_string());
    }
    args.extend(extra);
    K8sAlias::Filtered(args)
}

fn build_kubectl_get_args(global: &KubectlGlobalArgs, mut args: Vec<String>) -> Vec<String> {
    let tokens = core::arg_tokenizer::tokenize(&args);
    let index = core::arg_tokenizer::injection_point(&tokens, args.len());
    args.splice(index..index, global.to_args());
    args
}

fn build_kubectl_logs_args(
    global: &KubectlGlobalArgs,
    pod: String,
    container: Option<String>,
) -> Vec<String> {
    let mut args = build_k8s_logs_args(pod, container);
    args.splice(1..1, global.to_args());
    args
}

fn build_kubectl_passthrough_args(
    global: &KubectlGlobalArgs,
    args: Vec<OsString>,
) -> Vec<OsString> {
    global
        .to_args()
        .into_iter()
        .map(OsString::from)
        .chain(args)
        .collect()
}

/// Leading pnpm global flags (recursive / workspace-root), forwarded to pnpm.
///
/// These are appended *after* the subcommand by the callers (e.g. `run_install`
/// builds `pnpm install <flags>`), i.e. `pnpm -r install` typed by the user runs
/// as `pnpm install -r`. This is behavior-preserving: `-r`/`-w`/`--filter` are
/// root-level pnpm options accepted in either position (same established pattern
/// already used for `--filter`). Verified against pnpm 9.15.4: `pnpm install
/// --help` lists `-r, --recursive`, `-w, --workspace-root` and `--filter` as
/// options of `install` itself, and `pnpm <flag> <sub>` vs `pnpm <sub> <flag>`
/// produce byte-identical output on `ls` and `outdated` for all three flags. If a
/// future pnpm makes position significant, emit these before the subcommand
/// instead (as the passthrough path already does via merge order).
fn pnpm_global_flags(recursive: bool, workspace_root: bool) -> Vec<String> {
    let mut flags = Vec::new();
    if recursive {
        flags.push("-r".to_string());
    }
    if workspace_root {
        flags.push("-w".to_string());
    }
    flags
}

/// Merge pnpm global flags + filters with the subcommand args (String-based commands).
fn merge_pnpm_args(
    filters: &[String],
    recursive: bool,
    workspace_root: bool,
    args: &[String],
) -> Vec<String> {
    pnpm_global_flags(recursive, workspace_root)
        .into_iter()
        .chain(filters.iter().map(|filter| format!("--filter={}", filter)))
        .chain(args.iter().cloned())
        .collect()
}

/// Same as `merge_pnpm_args` but OsString-based, for passthrough compatibility.
fn merge_pnpm_args_os(
    filters: &[String],
    recursive: bool,
    workspace_root: bool,
    args: &[OsString],
) -> Vec<OsString> {
    pnpm_global_flags(recursive, workspace_root)
        .into_iter()
        .map(OsString::from)
        .chain(
            filters
                .iter()
                .map(|filter| OsString::from(format!("--filter={}", filter))),
        )
        .chain(args.iter().cloned())
        .collect()
}

/// Validate that pnpm filters are only used in the global context, not before subcommands like tsc.
fn validate_pnpm_filters(filters: &[String], command: &PnpmCommands) -> Option<String> {
    // Check if this is a Build or Typecheck command with filters
    match command {
        PnpmCommands::Typecheck { .. } => {
            // FIXME: if filters are present, we should find out which workspaces are selected before running rtk dedicated commands
            if !filters.is_empty() {
                let cmd_name = match command {
                    PnpmCommands::Typecheck { .. } => "tsc",
                    _ => unreachable!(),
                };
                let msg = format!(
                    "[rtk] warning: --filter is not yet supported for pnpm {}, filters preceding the subcommand will be ignored",
                    cmd_name
                );
                return Some(msg);
            }
            None
        }
        _ => None,
    }
}

/// Warn when pnpm global flags (`-r`/`-w`) are dropped for subcommands that don't
/// forward them (Typecheck delegates to `tsc` and ignores them), mirroring the
/// `--filter` warning in `validate_pnpm_filters`. Not reachable via the hook
/// rewriter (`typecheck` isn't a rewritten pnpm subcommand) but possible manually.
fn validate_pnpm_globals(
    recursive: bool,
    workspace_root: bool,
    command: &PnpmCommands,
) -> Option<String> {
    match command {
        PnpmCommands::Typecheck { .. } if recursive || workspace_root => {
            let mut flags = Vec::new();
            if recursive {
                flags.push("-r");
            }
            if workspace_root {
                flags.push("-w");
            }
            Some(format!(
                "[rtk] warning: pnpm tsc does not support {} — ignored",
                flags.join(", ")
            ))
        }
        _ => None,
    }
}

pub fn entry() -> i32 {
    // Reset SIGPIPE to default handler so writing to a closed pipe
    // e.g `rtk git log | head` exits silently instead of panicking.
    // Rust ignores SIGPIPE by default and with panic="abort" in the
    // release profile that becomes SIGABRT + coredump.
    #[cfg(unix)]
    #[allow(unsafe_code)]
    // nosemgrep: unsafe-block
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }

    #[cfg(feature = "example-plugins")]
    example_plugins::register_all();

    match run_cli() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("rtk: {:#}", e);
            1
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn uninstall_init_dispatch<UninstallHermes, UninstallStandard>(
    agent: Option<AgentTarget>,
    global: bool,
    gemini: bool,
    codex: bool,
    patch_mode: hooks::init::PatchMode,
    ctx: hooks::init::InitContext,
    uninstall_hermes: UninstallHermes,
    uninstall_standard: UninstallStandard,
) -> Result<i32>
where
    UninstallHermes: FnOnce(hooks::init::InitContext) -> Result<()>,
    UninstallStandard: FnOnce(
        bool,
        bool,
        bool,
        bool,
        bool,
        bool,
        hooks::init::PatchMode,
        hooks::init::InitContext,
    ) -> Result<i32>,
{
    if agent == Some(AgentTarget::Hermes) {
        uninstall_hermes(ctx)?;
        Ok(0)
    } else if agent == Some(AgentTarget::Trae) {
        hooks::init::uninstall_trae_mode(global, ctx)?;
        Ok(0)
    } else if agent == Some(AgentTarget::Antigravity) {
        hooks::init::uninstall_antigravity_mode(global, ctx)?;
        Ok(0)
    } else if agent == Some(AgentTarget::Droid) {
        hooks::init::uninstall_droid(global, ctx)?;
        Ok(0)
    } else if agent == Some(AgentTarget::Vibe) {
        hooks::init::uninstall_vibe(ctx)?;
        Ok(0)
    } else {
        let cursor = agent == Some(AgentTarget::Cursor);
        let pi = agent == Some(AgentTarget::Pi);
        let omp = agent == Some(AgentTarget::Omp);
        uninstall_standard(global, gemini, codex, cursor, pi, omp, patch_mode, ctx)
    }
}

fn is_native_test_expression(command: &[String]) -> bool {
    match command.first().map(String::as_str) {
        // `!` and `(` are shell syntax too, so they only mark a native
        // expression when what they apply to is one.
        Some("!") | Some("(") => is_native_test_expression(&command[1..]),
        Some(arg) => arg.starts_with('-'),
        None => false,
    }
}

/// Strip the shell grouping a command carries, returning how many negations were
/// removed along with the command itself.
///
/// `!` and `( … )` are both `test`'s syntax and the shell's, and
/// [`is_native_test_expression`] already treats them as possible native
/// prefixes. A command behind them is not a native expression, so it runs
/// through the test filter — and the negation and grouping the joined `sh -c`
/// string used to get from the shell have to come from somewhere.
///
/// They nest, so they are stripped in one loop until neither applies: a single
/// pass of each leaves `! ( cmd )` with `(` as its program, which is not found
/// — and the negation would then turn that 127 into a reported *pass* for a
/// command that never ran.
fn split_leading_negations(command: Vec<String>) -> (usize, Vec<String>) {
    let mut command = command;
    let mut negations = 0;

    loop {
        let bangs = command.iter().take_while(|token| *token == "!").count();
        // All `!` and nothing to negate: leave it alone so the runner reports it.
        if bangs > 0 && bangs < command.len() {
            negations += bangs;
            command = command[bangs..].to_vec();
            continue;
        }
        if let Some(grouped) = strip_outer_group(&command) {
            command = grouped;
            continue;
        }
        return (negations, command);
    }
}

/// Peel one `( … )` that wraps the whole command.
///
/// The parentheses must balance across the command, so `( a ) b ( c )` — where
/// the first `(` closes before the end — keeps both of them.
fn strip_outer_group(command: &[String]) -> Option<Vec<String>> {
    if command.len() <= 2 || command.first()? != "(" || command.last()? != ")" {
        return None;
    }

    let mut depth = 0usize;
    for (index, token) in command.iter().enumerate() {
        match token.as_str() {
            "(" => depth += 1,
            ")" => depth = depth.checked_sub(1)?,
            _ => {}
        }
        if depth == 0 && index + 1 < command.len() {
            return None;
        }
    }

    (depth == 0).then(|| command[1..command.len() - 1].to_vec())
}

/// `--shell` runs one complete script, so it takes exactly one positional.
///
/// Clap cannot express "exactly one value for this positional when that flag is
/// present", and `run` spells the same rule as `conflicts_with`/`requires`
/// around its own `-c`. Enforcing it here keeps the other three surfaces
/// answering with a usage error instead of failing mid-execution — reported by
/// the subcommand that was asked, so the usage line names it.
fn require_single_script(subcommand: &str, shell: Option<&str>, command: &[String]) {
    use clap::CommandFactory;

    if shell.is_none() || command.len() == 1 {
        return;
    }

    let mut cli = Cli::command();
    let mut surface = cli
        .find_subcommand_mut(subcommand)
        .expect("every caller names its own subcommand")
        .clone()
        // Taken on its own, the subcommand's usage line reads `test …` — the
        // name of the POSIX utility `rtk test` shadows. Spell the binary the
        // caller actually typed.
        .bin_name(format!("rtk {subcommand}"));
    surface
        .error(
            ErrorKind::WrongNumberOfValues,
            core::shell::SHELL_ARITY_MESSAGE,
        )
        .exit();
}

/// Whether this invocation runs the daily telemetry ping. A parsed
/// `rtk hook …` command does not: the hook processors run before every
/// command an agent runs. Neither does `rtk telemetry forget`: the send thread
/// would outlive the command and could write the ping marker back after
/// `forget` deleted it. Anything clap rejects (help, version, a passthrough
/// command) still runs it.
fn pings_telemetry(parsed: &Result<Cli, clap::Error>) -> bool {
    !matches!(
        parsed,
        Ok(Cli {
            command: Commands::Hook { .. }
                | Commands::Telemetry {
                    command: core::telemetry_cmd::TelemetrySubcommand::Forget,
                },
            ..
        })
    )
}

fn run_cli() -> Result<i32> {
    let parsed = try_parse_cli_from(std::env::args_os());

    // Fire-and-forget telemetry ping (1/day, non-blocking)
    if pings_telemetry(&parsed) {
        core::telemetry::maybe_ping();
    }

    let cli = match parsed {
        Ok(cli) => cli,
        Err(e) => {
            if matches!(e.kind(), ErrorKind::DisplayHelp | ErrorKind::DisplayVersion) {
                e.exit();
            }
            return run_fallback(e);
        }
    };

    // Warn if installed hook is outdated/missing (1/day, non-blocking).
    // Skip for Gain (shows its own inline warning), Init/Verify (manage the
    // hook themselves), and Hook: its stderr lands in the agent's hook
    // stream, and the parse behind the check has no place on the hook path.
    if !matches!(
        cli.command,
        Commands::Gain(..)
            | Commands::Init { .. }
            | Commands::Verify { .. }
            | Commands::Hook { .. }
    ) {
        hooks::hook_check::maybe_warn();
    }

    // Runtime integrity check for operational commands.
    // Meta commands (init, gain, verify, config, etc.) skip the check
    // because they don't go through the hook pipeline.
    if is_operational_command(&cli.command) {
        hooks::integrity::runtime_check()?;
    }

    let code = match cli.command {
        Commands::Ls { args } => ls::run(&args, cli.verbose)?,

        Commands::Tree { args } => tree::run(&args, cli.verbose)?,

        // ISSUE #989: support multiple files (cat file1 file2 → rtk read file1 file2)
        Commands::Read {
            files,
            level,
            max_lines,
            head_lines,
            tail_lines,
            line_numbers,
        } => {
            let mut had_error = false;
            let mut stdin_seen = false;
            for file in &files {
                let result = if file == Path::new("-") {
                    if stdin_seen {
                        eprintln!("rtk: warning: stdin specified more than once");
                        continue;
                    }
                    stdin_seen = true;
                    read::run_stdin(
                        level,
                        max_lines,
                        head_lines,
                        tail_lines,
                        line_numbers,
                        cli.verbose,
                    )
                } else {
                    read::run(
                        file,
                        level,
                        max_lines,
                        head_lines,
                        tail_lines,
                        line_numbers,
                        cli.verbose,
                    )
                };
                if let Err(e) = result {
                    eprintln!("cat: {}: {}", file.display(), e.root_cause());
                    had_error = true;
                }
            }
            if had_error { 1 } else { 0 }
        }

        Commands::Smart {
            file,
            model,
            force_download,
        } => {
            local_llm::run(&file, &model, force_download, cli.verbose)?;
            0
        }

        Commands::Git {
            directory,
            config_override,
            git_dir,
            work_tree,
            no_pager,
            no_optional_locks,
            bare,
            literal_pathspecs,
            command,
        } => {
            // Build global git args (inserted between "git" and subcommand)
            let mut global_args: Vec<String> = Vec::new();
            for dir in &directory {
                global_args.push("-C".to_string());
                global_args.push(dir.clone());
            }
            for cfg in &config_override {
                global_args.push("-c".to_string());
                global_args.push(cfg.clone());
            }
            if let Some(ref dir) = git_dir {
                global_args.push("--git-dir".to_string());
                global_args.push(dir.clone());
            }
            if let Some(ref tree) = work_tree {
                global_args.push("--work-tree".to_string());
                global_args.push(tree.clone());
            }
            if no_pager {
                global_args.push("--no-pager".to_string());
            }
            if no_optional_locks {
                global_args.push("--no-optional-locks".to_string());
            }
            if bare {
                global_args.push("--bare".to_string());
            }
            if literal_pathspecs {
                global_args.push("--literal-pathspecs".to_string());
            }

            match command {
                GitCommands::Diff { args } => git_cmd::run(
                    git_cmd::GitCommand::Diff,
                    &args,
                    None,
                    cli.verbose,
                    &global_args,
                )?,
                GitCommands::Log { args } => git_cmd::run(
                    git_cmd::GitCommand::Log,
                    &args,
                    None,
                    cli.verbose,
                    &global_args,
                )?,
                GitCommands::Status { args } => git_cmd::run(
                    git_cmd::GitCommand::Status,
                    &args,
                    None,
                    cli.verbose,
                    &global_args,
                )?,
                GitCommands::Show { args } => git_cmd::run(
                    git_cmd::GitCommand::Show,
                    &args,
                    None,
                    cli.verbose,
                    &global_args,
                )?,
                GitCommands::Add { args } => git_cmd::run(
                    git_cmd::GitCommand::Add,
                    &args,
                    None,
                    cli.verbose,
                    &global_args,
                )?,
                GitCommands::Commit { args } => git_cmd::run(
                    git_cmd::GitCommand::Commit,
                    &args,
                    None,
                    cli.verbose,
                    &global_args,
                )?,
                GitCommands::Checkout { args } => git_cmd::run(
                    git_cmd::GitCommand::Checkout,
                    &args,
                    None,
                    cli.verbose,
                    &global_args,
                )?,
                GitCommands::Push { args } => git_cmd::run(
                    git_cmd::GitCommand::Push,
                    &args,
                    None,
                    cli.verbose,
                    &global_args,
                )?,
                GitCommands::Pull { args } => git_cmd::run(
                    git_cmd::GitCommand::Pull,
                    &args,
                    None,
                    cli.verbose,
                    &global_args,
                )?,
                GitCommands::Branch { args } => git_cmd::run(
                    git_cmd::GitCommand::Branch,
                    &args,
                    None,
                    cli.verbose,
                    &global_args,
                )?,
                GitCommands::Fetch { args } => git_cmd::run(
                    git_cmd::GitCommand::Fetch,
                    &args,
                    None,
                    cli.verbose,
                    &global_args,
                )?,
                GitCommands::Stash { subcommand, args } => git_cmd::run(
                    git_cmd::GitCommand::Stash { subcommand },
                    &args,
                    None,
                    cli.verbose,
                    &global_args,
                )?,
                GitCommands::Worktree { args } => git_cmd::run(
                    git_cmd::GitCommand::Worktree,
                    &args,
                    None,
                    cli.verbose,
                    &global_args,
                )?,
                GitCommands::Other(args) => {
                    git_cmd::run_passthrough(&args, &global_args, cli.verbose)?
                }
                GitCommands::LsTree { args } => git_cmd::run(
                    git_cmd::GitCommand::LsTree,
                    &args,
                    None,
                    cli.verbose,
                    &global_args,
                )?,
            }
        }

        Commands::Gh { subcommand, args } => gh_cmd::run(&subcommand, &args, cli.verbose)?,

        Commands::Glab {
            repo,
            group,
            subcommand,
            args,
        } => glab_cmd::run(
            &subcommand,
            &args,
            repo.as_deref(),
            group.as_deref(),
            cli.verbose,
        )?,

        Commands::Aws { subcommand, args } => aws_cmd::run(&subcommand, &args, cli.verbose)?,

        Commands::Psql { args } => psql_cmd::run(&args, cli.verbose)?,

        Commands::Pnpm {
            filter,
            recursive,
            workspace_root,
            command,
        } => {
            // Warns user if filters are used with unsupported subcommands like typecheck
            if let Some(warning) = validate_pnpm_filters(&filter, &command) {
                eprintln!("{}", warning);
            }
            if let Some(warning) = validate_pnpm_globals(recursive, workspace_root, &command) {
                eprintln!("{}", warning);
            }

            match command {
                PnpmCommands::List { depth, args } => pnpm_cmd::run(
                    pnpm_cmd::PnpmCommand::List { depth },
                    &merge_pnpm_args(&filter, recursive, workspace_root, &args),
                    cli.verbose,
                )?,
                PnpmCommands::Outdated { args } => pnpm_cmd::run(
                    pnpm_cmd::PnpmCommand::Outdated,
                    &merge_pnpm_args(&filter, recursive, workspace_root, &args),
                    cli.verbose,
                )?,
                PnpmCommands::Install { args } => pnpm_cmd::run(
                    pnpm_cmd::PnpmCommand::Install,
                    &merge_pnpm_args(&filter, recursive, workspace_root, &args),
                    cli.verbose,
                )?,
                PnpmCommands::Typecheck { args } => tsc_cmd::run(Some("pnpm"), &args, cli.verbose)?,
                PnpmCommands::Other(args) => pnpm_cmd::run_passthrough(
                    &merge_pnpm_args_os(&filter, recursive, workspace_root, &args),
                    cli.verbose,
                )?,
            }
        }

        Commands::Err { shell, command } => {
            require_single_script("err", shell.as_deref(), &command);
            runner::run_err(&command, shell.as_deref(), cli.verbose)
                .context("Failed to run err command")?
        }

        Commands::Test { shell, command } => {
            require_single_script("test", shell.as_deref(), &command);
            // A native `test` expression (`rtk test -f Cargo.toml`) still goes
            // to the real `test` binary; `--shell` means the caller asked for a
            // script, so it never takes that path.
            if shell.is_none() && is_native_test_expression(&command) {
                let args: Vec<OsString> = command.into_iter().map(OsString::from).collect();
                core::runner::run_passthrough("test", &args, cli.verbose)?
            } else {
                // `rtk test ! <cmd>` negates the command's exit status. The
                // joined `sh -c` string used to get that from the shell; direct
                // execution applies it here instead, so the boundaries survive
                // and no shell is interposed for it.
                let (negations, command) = split_leading_negations(command);
                let code = runner::run_test(&command, shell.as_deref(), cli.verbose)
                    .context("Failed to run test command")?;
                if negations % 2 == 1 {
                    i32::from(code == 0)
                } else {
                    code
                }
            }
        }

        Commands::Json {
            file,
            depth,
            keys_only,
        } => {
            if file == Path::new("-") {
                json_cmd::run_stdin(depth, keys_only, cli.verbose)?;
            } else {
                json_cmd::run(&file, depth, keys_only, cli.verbose)?;
            }
            0
        }

        Commands::Deps { path } => {
            deps::run(&path, cli.verbose)?;
            0
        }

        Commands::Env { filter } => {
            env_cmd::run(filter.as_deref(), cli.verbose)?;
            0
        }

        Commands::Find { args } => find_cmd::run_from_args(&args, cli.verbose)?,

        Commands::Diff { file1, file2 } => {
            if let Some(f2) = file2 {
                diff_cmd::run(&file1, &f2, cli.verbose)?
            } else if file1.as_os_str() == "-" {
                diff_cmd::run_stdin(cli.verbose)?;
                0
            } else {
                // `diff` rejects a lone file operand as a usage error, exit 2,
                // before opening it, so `diff <file> && next` stops here too.
                eprintln!("diff: missing operand after '{}'", file1.display());
                2
            }
        }

        Commands::Log { file } => {
            if let Some(f) = file {
                log_cmd::run_file(&f, cli.verbose)?;
            } else {
                log_cmd::run_stdin(cli.verbose)?;
            }
            0
        }

        Commands::Dotnet { command } => match command {
            DotnetCommands::Build { args } => dotnet_cmd::run_build(&args, cli.verbose)?,
            DotnetCommands::Test { args } => dotnet_cmd::run_test(&args, cli.verbose)?,
            DotnetCommands::Restore { args } => dotnet_cmd::run_restore(&args, cli.verbose)?,
            DotnetCommands::Format { args } => dotnet_cmd::run_format(&args, cli.verbose)?,
            DotnetCommands::Other(args) => dotnet_cmd::run_passthrough(&args, cli.verbose)?,
        },

        Commands::Docker { command } => match command {
            DockerCommands::Ps { all } => {
                let cmd = if all {
                    container::ContainerCmd::DockerPsAll
                } else {
                    container::ContainerCmd::DockerPs
                };
                container::run(cmd, &[], cli.verbose)?
            }
            DockerCommands::Images => {
                container::run(container::ContainerCmd::DockerImages, &[], cli.verbose)?
            }
            DockerCommands::Logs { container: c } => {
                container::run(container::ContainerCmd::DockerLogs, &[c], cli.verbose)?
            }
            DockerCommands::Compose { command: compose } => match compose {
                ComposeCommands::Ps { all } => container::run_compose_ps(all, cli.verbose)?,
                ComposeCommands::Logs { service, tail } => {
                    container::run_compose_logs(service.as_deref(), tail, cli.verbose)?
                }
                ComposeCommands::Build { service } => {
                    container::run_compose_build(service.as_deref(), cli.verbose)?
                }
                ComposeCommands::Other(args) => {
                    container::run_compose_passthrough(&args, cli.verbose)?
                }
            },
            DockerCommands::Other(args) => container::run_docker_passthrough(&args, cli.verbose)?,
        },

        Commands::Kubectl { global, command } => match command {
            KubectlCommands::Get { args } => {
                let args = build_kubectl_get_args(&global, args);
                container::run_kubectl_get(&args, cli.verbose)?
            }
            KubectlCommands::Pods {
                selector,
                all,
                extra,
            } => match build_kubectl_alias_args("pods", &global, selector, all, extra) {
                K8sAlias::Filtered(args) => {
                    container::run(container::ContainerCmd::KubectlPods, &args, cli.verbose)?
                }
                K8sAlias::Raw(args) => container::run_kubectl_passthrough(&args, cli.verbose)?,
            },
            KubectlCommands::Services {
                selector,
                all,
                extra,
            } => match build_kubectl_alias_args("services", &global, selector, all, extra) {
                K8sAlias::Filtered(args) => {
                    container::run(container::ContainerCmd::KubectlServices, &args, cli.verbose)?
                }
                K8sAlias::Raw(args) => container::run_kubectl_passthrough(&args, cli.verbose)?,
            },
            KubectlCommands::Logs { pod, container: c } => {
                let args = build_kubectl_logs_args(&global, pod, c);
                container::run(container::ContainerCmd::KubectlLogs, &args, cli.verbose)?
            }
            KubectlCommands::Other(args) => {
                let args = build_kubectl_passthrough_args(&global, args);
                container::run_kubectl_passthrough(&args, cli.verbose)?
            }
        },

        Commands::Oc { command } => match command {
            OcCommands::Get { args } => container::run_oc_get(&args, cli.verbose)?,
            OcCommands::Pods {
                namespace,
                all,
                extra,
            } => match build_k8s_namespace_args("pods", namespace, all, extra) {
                K8sAlias::Filtered(args) => container::k8s_pods("oc", &args, cli.verbose)?,
                K8sAlias::Raw(argv) => core::runner::run_passthrough("oc", &argv, cli.verbose)?,
            },
            OcCommands::Services {
                namespace,
                all,
                extra,
            } => match build_k8s_namespace_args("services", namespace, all, extra) {
                K8sAlias::Filtered(args) => container::k8s_services("oc", &args, cli.verbose)?,
                K8sAlias::Raw(argv) => core::runner::run_passthrough("oc", &argv, cli.verbose)?,
            },
            OcCommands::Logs { pod, container: c } => {
                let args = build_k8s_logs_args(pod, c);
                container::k8s_logs("oc", &args, cli.verbose)?
            }
            OcCommands::Other(args) => container::run_oc_passthrough(&args, cli.verbose)?,
        },

        Commands::Summary { shell, command } => {
            require_single_script("summary", shell.as_deref(), &command);
            summary::run(&command, shell.as_deref(), cli.verbose)
                .context("Failed to run summary command")?
        }

        Commands::Grep {
            max_len,
            max,
            context_only,
            extra_args,
        } => search::run(
            search::Engine::Grep,
            max_len,
            max,
            context_only,
            &extra_args,
            cli.verbose,
        )?,
        Commands::AstGrep { extra_args } => ast_grep_cmd::run(&extra_args)?,
        Commands::Rg { extra_args } => {
            search::run(search::Engine::Rg, 80, 200, false, &extra_args, cli.verbose)?
        }

        Commands::Init {
            global,
            opencode,
            gemini,
            agent,
            show,
            claude_md,
            hook_only,
            auto_patch,
            no_patch,
            trust_filters,
            no_trust_filters,
            uninstall,
            codex,
            copilot,
            dry_run,
        } => {
            let ctx = hooks::init::InitContext {
                verbose: cli.verbose,
                dry_run,
                awareness: if show || uninstall {
                    core::config::AwarenessLevel::default()
                } else {
                    configured_awareness_level()
                },
            };
            let patch_mode = if auto_patch {
                hooks::init::PatchMode::Auto
            } else if no_patch {
                hooks::init::PatchMode::Skip
            } else {
                hooks::init::PatchMode::Ask
            };
            if show {
                hooks::init::show_config(codex, agent == Some(AgentTarget::Omp))?;
            } else if uninstall && copilot {
                if global {
                    hooks::init::uninstall_copilot_global(ctx)?;
                } else {
                    hooks::init::uninstall_copilot(ctx)?;
                }
            } else if uninstall {
                return uninstall_init_dispatch(
                    agent,
                    global,
                    gemini,
                    codex,
                    patch_mode,
                    ctx,
                    hooks::init::uninstall_hermes,
                    hooks::init::uninstall_with_patch_mode,
                );
            } else if gemini {
                hooks::init::run_gemini(global, hook_only, patch_mode, ctx)?;
            } else if copilot {
                if global {
                    hooks::init::run_copilot_global(ctx)?;
                } else {
                    hooks::init::run_copilot(ctx)?;
                }
            } else if agent == Some(AgentTarget::Pi) {
                hooks::init::run_pi_mode_with_patch_mode(global, patch_mode, ctx)?
            } else if agent == Some(AgentTarget::Trae) {
                hooks::init::run_trae_mode(global, ctx)?
            } else if agent == Some(AgentTarget::Omp) {
                hooks::init::run_omp_mode_with_patch_mode(global, patch_mode, ctx)?
            } else if agent == Some(AgentTarget::Kilocode) {
                if global {
                    anyhow::bail!("Kilo Code is project-scoped. Use: rtk init --agent kilocode");
                }
                hooks::init::run_kilocode_mode(ctx)?;
            } else if agent == Some(AgentTarget::Antigravity) {
                hooks::init::run_antigravity_mode(global, ctx)?;
            } else if agent == Some(AgentTarget::Kimi) {
                if global {
                    anyhow::bail!("Kimi AI is project-scoped. Use: rtk init --agent kimi");
                }
                hooks::init::run_kimi_mode(ctx)?;
            } else if agent == Some(AgentTarget::Hermes) {
                hooks::init::run_hermes_mode(ctx)?;
            } else if agent == Some(AgentTarget::Droid) {
                hooks::init::run_droid_mode(global, ctx)?;
            } else if agent == Some(AgentTarget::Vibe) {
                hooks::init::run_vibe_mode(global, hook_only, patch_mode, ctx)?;
            } else {
                let install_opencode = opencode;
                let install_cursor = agent == Some(AgentTarget::Cursor);
                let install_windsurf = agent == Some(AgentTarget::Windsurf);
                let install_cline = agent == Some(AgentTarget::Cline);
                // Sibling agents (Cursor, Windsurf, Cline) fall through to this
                // shared init path; only the default (no --agent) or an explicit
                // Claude target should install Claude Code files. Without this
                // guard, `rtk init -g --agent cursor` writes into ~/.claude (#2097).
                let install_claude = !install_cursor && !install_windsurf && !install_cline;

                hooks::init::run(
                    global,
                    install_claude,
                    install_opencode,
                    install_cursor,
                    install_windsurf,
                    install_cline,
                    claude_md,
                    hook_only,
                    codex,
                    patch_mode,
                    ctx,
                )?;
                let filter_trust = if trust_filters {
                    hooks::init::FilterTrust::Trust
                } else if no_trust_filters || auto_patch {
                    hooks::init::FilterTrust::Skip
                } else {
                    hooks::init::FilterTrust::Ask
                };
                hooks::init::finalize_filter_trust(global, dry_run, filter_trust)?;
            }
            0
        }

        Commands::Wget { url, output, args } => {
            if output.as_deref() == Some("-") {
                wget_cmd::run_stdout(&url, &args, cli.verbose)?
            } else {
                // Pass -O <file> through to wget via args
                let mut all_args = Vec::new();
                if let Some(out_file) = &output {
                    all_args.push("-O".to_string());
                    all_args.push(out_file.clone());
                }
                all_args.extend(args);
                wget_cmd::run(&url, &all_args, cli.verbose)?
            }
        }

        Commands::Nix { args } => nix_cmd::run(&args, cli.verbose)?,

        Commands::Wc { args } => wc_cmd::run(&args, cli.verbose)?,

        Commands::Gain(gain_args) => {
            #[cfg(windows)]
            analytics::gain::configure_console_color();
            let GainArgs {
                project,
                graph,
                history,
                quota,
                tier,
                daily,
                weekly,
                monthly,
                all,
                format,
                failures,
                recalls,
                reset,
                yes,
                watch,
                text,
                by_method,
                by_rule,
                by_layer,
                by_pipeline,
                pipeline,
                shadow,
            } = *gain_args;
            // The attribution arms must not drop flags the user passed:
            // `--reset --yes --by-method` must reset, and `--format json`
            // must print JSON, not styled text.
            if reset
                && (pipeline.is_some() || by_method || by_rule || by_layer || by_pipeline || shadow)
            {
                analytics::gain::run_reset(yes)?;
            }
            if let Some(name) = pipeline {
                analytics::gain::run_pipeline_detail(&name)?;
                return Ok(0);
            }
            if by_method || by_rule || by_layer || by_pipeline || shadow {
                analytics::gain::run_attribution(
                    by_method,
                    by_rule,
                    by_layer,
                    by_pipeline,
                    shadow,
                    &format,
                )?;
                return Ok(0);
            }
            analytics::gain::run(
                project, // added: pass project flag
                graph,
                history,
                quota,
                &tier,
                daily,
                weekly,
                monthly,
                all,
                &format,
                failures,
                recalls,
                reset,
                yes,
                watch,
                text,
                cli.verbose,
            )?;
            0
        }

        #[cfg(feature = "engine")]
        Commands::Pipeline { command } => match *command {
            PipelineCommands::Show { name } => core::pipeline_cmd::run_show(name.as_deref())?,
            PipelineCommands::Validate => core::pipeline_cmd::run_validate()?,
            PipelineCommands::Explain {
                agent,
                tool,
                file,
                ranged,
                format,
                command,
                last,
            } => {
                if last {
                    core::pipeline_cmd::run_explain_last()?
                } else {
                    let tool = tool.unwrap_or_else(|| {
                        if file.is_some() {
                            "Read".to_string()
                        } else {
                            "Bash".to_string()
                        }
                    });
                    core::pipeline_cmd::run_explain(
                        &agent,
                        &tool,
                        format.as_deref(),
                        command.as_deref(),
                        file.as_deref(),
                        !ranged,
                    )?
                }
            }
            PipelineCommands::Test => core::pipeline_cmd::run_test()?,
            PipelineCommands::Bench { file } => core::pipeline_cmd::run_bench(&file)?,
            PipelineCommands::Status => core::pipeline_cmd::run_status()?,
            PipelineCommands::Share {
                action: Some(ShareCommands::Publish { name, force }),
                ..
            } => core::pipeline_remote::run_publish(name.as_deref(), force)?,
            PipelineCommands::Share {
                action: None,
                name,
                md,
                gist,
                force,
            } => core::pipeline_cmd::run_share(name.as_deref(), md, gist, force)?,
            PipelineCommands::Add {
                source,
                name,
                force,
                shadow,
            } => core::pipeline_cmd::run_add(&source, name.as_deref(), force, shadow)?,
            PipelineCommands::Promote {
                name,
                discard,
                force,
            } => core::pipeline_cmd::run_promote(&name, discard, force)?,
            PipelineCommands::Search { query } => {
                core::pipeline_remote::run_search(query.as_deref())?
            }
            PipelineCommands::Eval { name, start, stop } => {
                core::pipeline_cmd::run_eval(&name, start, stop)?
            }
            PipelineCommands::Log { action } => match action {
                PipelineLogCommands::On => core::pipeline_cmd::run_log_toggle(true)?,
                PipelineLogCommands::Off => core::pipeline_cmd::run_log_toggle(false)?,
                PipelineLogCommands::Tail { limit } => {
                    core::pipeline_cmd::run_log_show(limit, None)?
                }
                PipelineLogCommands::Show { rule, limit } => {
                    core::pipeline_cmd::run_log_show(limit, rule.as_deref())?
                }
            },
        },

        #[cfg(feature = "engine")]
        Commands::Tasks { command } => match *command {
            TasksCommands::List => core::task_cmd::run_tasks_list()?,
        },

        #[cfg(feature = "engine")]
        Commands::Plugins { command } => match command {
            PluginsCommands::New { name } => core::plugins_cmd::run_new(&name)?,
            PluginsCommands::List => core::plugins_cmd::run_list()?,
            PluginsCommands::Build => core::plugins_cmd::run_build()?,
        },

        #[cfg(feature = "engine")]
        Commands::Methods { command } => match *command {
            MethodsCommands::List => core::pipeline_cmd::run_methods_list()?,
        },

        Commands::CcEconomics {
            daily,
            weekly,
            monthly,
            all,
            format,
        } => {
            analytics::cc_economics::run(daily, weekly, monthly, all, &format, cli.verbose)?;
            0
        }

        Commands::Config { create, action } => {
            match action {
                Some(ConfigAction::Recall { mode: None }) => {
                    core::config::show_recall_mode()?;
                }
                Some(ConfigAction::Recall { mode: Some(mode) }) => {
                    use core::retriever::RecoveryMode;
                    let parsed = match mode.as_str() {
                        "sqlite" => RecoveryMode::Sqlite,
                        "tee" => RecoveryMode::Tee,
                        "disabled" => RecoveryMode::Disabled,
                        other => anyhow::bail!(
                            "unknown recall mode '{other}' (expected: sqlite, tee, disabled)"
                        ),
                    };
                    let path = core::config::set_recall_mode(parsed)?;
                    println!("recall mode set to {mode} in {}", path.display());
                }
                None => {
                    if create {
                        let path = core::config::Config::create_default()?;
                        println!("Created: {}", path.display());
                    } else {
                        core::config::show_config()?;
                    }
                }
            }
            0
        }

        Commands::Vitest { ref args } => vitest_cmd::run_vitest(args, cli.verbose)?,
        Commands::Jest { ref args } => vitest_cmd::run_jest(args, cli.verbose)?,

        Commands::Ctest { args } => ctest_cmd::run(&args, cli.verbose)?,

        Commands::Prisma { command } => match command {
            PrismaCommands::Generate { args } => {
                prisma_cmd::run(prisma_cmd::PrismaCommand::Generate, &args, cli.verbose)?
            }
            PrismaCommands::Migrate { command } => match command {
                PrismaMigrateCommands::Dev { name, args } => prisma_cmd::run(
                    prisma_cmd::PrismaCommand::Migrate {
                        subcommand: prisma_cmd::MigrateSubcommand::Dev { name },
                    },
                    &args,
                    cli.verbose,
                )?,
                PrismaMigrateCommands::Status { args } => prisma_cmd::run(
                    prisma_cmd::PrismaCommand::Migrate {
                        subcommand: prisma_cmd::MigrateSubcommand::Status,
                    },
                    &args,
                    cli.verbose,
                )?,
                PrismaMigrateCommands::Deploy { args } => prisma_cmd::run(
                    prisma_cmd::PrismaCommand::Migrate {
                        subcommand: prisma_cmd::MigrateSubcommand::Deploy,
                    },
                    &args,
                    cli.verbose,
                )?,
            },
            PrismaCommands::DbPush { args } => {
                prisma_cmd::run(prisma_cmd::PrismaCommand::DbPush, &args, cli.verbose)?
            }
        },

        Commands::Tsc { args } => tsc_cmd::run(None, &args, cli.verbose)?,

        Commands::Next { args } => next_cmd::run(&args, cli.verbose)?,

        Commands::Ng { args } => ng_cmd::run(&args, cli.verbose)?,

        Commands::Lint { args } => lint_cmd::run(None, &args, cli.verbose)?,

        Commands::Prettier { args } => prettier_cmd::run(&args, cli.verbose)?,

        Commands::Format { args } => format_cmd::run(&args, cli.verbose)?,

        Commands::Playwright { args } => playwright_cmd::run(&args, cli.verbose)?,

        Commands::Cargo { args } => cargo_cmd::run(&args, cli.verbose)?,

        Commands::Bun { command } => match command {
            BunCommands::Install { args } => bun_cmd::run_pkg("install", &args, cli.verbose)?,
            BunCommands::Add { args } => bun_cmd::run_pkg("add", &args, cli.verbose)?,
            BunCommands::Remove { args } => bun_cmd::run_pkg("remove", &args, cli.verbose)?,
            BunCommands::Run { args } => {
                let os_args: Vec<OsString> = std::iter::once(OsString::from("run"))
                    .chain(args.into_iter().map(OsString::from))
                    .collect();
                bun_cmd::run_passthrough(&os_args, cli.verbose)?
            }
            BunCommands::Build { args } => bun_cmd::run_build(&args, cli.verbose)?,
            BunCommands::Test { args } => bun_cmd::run_test(&args, cli.verbose)?,
            BunCommands::Pm { command } => match command {
                BunPmCommands::Ls { args } => bun_cmd::run_pm_ls(&args, cli.verbose)?,
                BunPmCommands::Other(args) => {
                    let os_args: Vec<OsString> =
                        std::iter::once(OsString::from("pm")).chain(args).collect();
                    bun_cmd::run_passthrough(&os_args, cli.verbose)?
                }
            },
            BunCommands::X { args } => run_bunx_tool(&args, cli.verbose, cli.skip_env)?,
            BunCommands::Other(args) => bun_cmd::run_passthrough(&args, cli.verbose)?,
        },

        Commands::Bunx { args } => run_bunx_tool(&args, cli.verbose, cli.skip_env)?,

        Commands::Deno { command } => match command {
            DenoCommands::Test { args } => deno_cmd::run_test(&args, cli.verbose)?,
            DenoCommands::Check { args } => deno_cmd::run_check(&args, cli.verbose)?,
            DenoCommands::Lint { args } => deno_cmd::run_lint(&args, cli.verbose)?,
            DenoCommands::Run { args } => {
                let os_args: Vec<OsString> = std::iter::once(OsString::from("run"))
                    .chain(args.into_iter().map(OsString::from))
                    .collect();
                deno_cmd::run_passthrough(&os_args, cli.verbose)?
            }
            DenoCommands::Task { args } => {
                let os_args: Vec<OsString> = std::iter::once(OsString::from("task"))
                    .chain(args.into_iter().map(OsString::from))
                    .collect();
                deno_cmd::run_passthrough(&os_args, cli.verbose)?
            }
            DenoCommands::Compile { args } => deno_cmd::run_compile(&args, cli.verbose)?,
            DenoCommands::Install { args } => {
                let os_args: Vec<OsString> = std::iter::once(OsString::from("install"))
                    .chain(args.into_iter().map(OsString::from))
                    .collect();
                deno_cmd::run_passthrough(&os_args, cli.verbose)?
            }
            DenoCommands::Other(args) => deno_cmd::run_passthrough(&args, cli.verbose)?,
        },

        Commands::Npm { args } => npm_cmd::run(&args, cli.verbose, cli.skip_env)?,

        Commands::Curl { args } => curl_cmd::run(&args, cli.verbose)?,

        Commands::Discover {
            project,
            limit,
            all,
            since,
            format,
        } => {
            discover::run(project.as_deref(), all, since, limit, &format, cli.verbose)?;
            0
        }

        Commands::Session {} => {
            analytics::session_cmd::run(cli.verbose)?;
            0
        }

        Commands::Telemetry { command } => {
            core::telemetry_cmd::run(&command)?;
            0
        }

        Commands::LlmProxy { command } => {
            llm_proxy::run(&command)?;
            0
        }

        Commands::Learn {
            project,
            all,
            since,
            format,
            write_rules,
            min_confidence,
            min_occurrences,
        } => {
            learn::run(
                project,
                all,
                since,
                format,
                write_rules,
                min_confidence,
                min_occurrences,
            )?;
            0
        }

        Commands::Npx { args } => {
            if args.is_empty() {
                anyhow::bail!("npx requires a command argument");
            }

            // Intelligent routing: delegate to specialized filters
            match args[0].as_str() {
                "tsc" | "typescript" => tsc_cmd::run(Some("npx"), &args[1..], cli.verbose)?,
                "eslint" => lint_cmd::run(Some("npx"), &args, cli.verbose)?,
                "prisma" => {
                    // Route to prisma_cmd based on subcommand
                    if args.len() > 1 {
                        let prisma_args: Vec<String> = args[2..].to_vec();
                        match args[1].as_str() {
                            "generate" => prisma_cmd::run(
                                prisma_cmd::PrismaCommand::Generate,
                                &prisma_args,
                                cli.verbose,
                            )?,
                            "db" if args.len() > 2 && args[2] == "push" => prisma_cmd::run(
                                prisma_cmd::PrismaCommand::DbPush,
                                &args[3..],
                                cli.verbose,
                            )?,
                            _ => {
                                // Passthrough other prisma subcommands
                                let timer = core::tracking::TimedExecution::start();
                                let mut cmd = core::utils::resolved_command("npx");
                                for arg in &args {
                                    cmd.arg(arg);
                                }
                                let status = cmd.status().context("Failed to run npx prisma")?;
                                let tracked = core::shell::with_args(
                                    "npx",
                                    &core::shell::display_args(&args),
                                );
                                timer.track_passthrough(
                                    &tracked,
                                    &core::tracking::passthrough_label(&tracked),
                                );
                                core::utils::exit_code_from_status(&status, "npx prisma")
                            }
                        }
                    } else {
                        let timer = core::tracking::TimedExecution::start();
                        let status = core::utils::resolved_command("npx")
                            .arg("prisma")
                            .status()
                            .context("Failed to run npx prisma")?;
                        timer.track_passthrough(
                            "npx prisma",
                            &core::tracking::passthrough_label("npx prisma"),
                        );
                        core::utils::exit_code_from_status(&status, "npx prisma")
                    }
                }
                "next" => next_cmd::run(&args[1..], cli.verbose)?,
                "prettier" => prettier_cmd::run(&args[1..], cli.verbose)?,
                "playwright" => playwright_cmd::run(&args[1..], cli.verbose)?,
                _ => npm_cmd::exec(&args, cli.verbose, cli.skip_env)?,
            }
        }

        Commands::Ruff { args } => ruff_cmd::run(&args, cli.verbose)?,

        Commands::Sqlfluff { args } => sqlfluff_cmd::run(&args, cli.verbose)?,

        Commands::Pytest { args } => pytest_cmd::run(&args, cli.verbose)?,

        Commands::Mypy { args } => mypy_cmd::run(&args, cli.verbose)?,

        Commands::Php { args } => php_cmd::run(&args, cli.verbose)?,

        Commands::Phpunit { args } => phpunit_cmd::run(&args, cli.verbose)?,

        Commands::Phpstan { args } => phpstan_cmd::run(&args, cli.verbose)?,

        Commands::Pest { args } => pest_cmd::run(&args, cli.verbose)?,

        Commands::Paratest { args } => paratest_cmd::run(&args, cli.verbose)?,

        Commands::Ecs { args } => ecs_cmd::run(&args, cli.verbose)?,

        Commands::Pint { args } => pint_cmd::run(&args, cli.verbose)?,

        Commands::Phpt { args } => phpt_cmd::run(&args, cli.verbose)?,

        Commands::Rake { args } => rake_cmd::run(&args, cli.verbose)?,

        Commands::Rubocop { args } => rubocop_cmd::run(&args, cli.verbose)?,

        Commands::Rspec { args } => rspec_cmd::run(&args, cli.verbose)?,

        Commands::Pip { args } => pip_cmd::run(&args, cli.verbose)?,

        Commands::Uv { args } => uv_cmd::run(&args, cli.verbose)?,

        Commands::Go { command } => match command {
            GoCommands::Test { args } => go_cmd::run_test(&args, cli.verbose)?,
            GoCommands::Build { args } => go_cmd::run_build(&args, cli.verbose)?,
            GoCommands::Vet { args } => go_cmd::run_vet(&args, cli.verbose)?,
            GoCommands::Other(args) => go_cmd::run_other(&args, cli.verbose)?,
        },

        Commands::Sbt { command } => match command {
            SbtCommands::Test { args } => sbt_cmd::run_test(&args, cli.verbose)?,
            SbtCommands::Compile { args } => sbt_cmd::run_compile(&args, cli.verbose)?,
            SbtCommands::Run { args } => sbt_cmd::run_run(&args, cli.verbose)?,
            SbtCommands::Other(args) => sbt_cmd::run_other(&args, cli.verbose)?,
        },

        Commands::Gt { command } => match command {
            GtCommands::Log { args } => gt_cmd::run_log(&args, cli.verbose)?,
            GtCommands::Submit { args } => gt_cmd::run_submit(&args, cli.verbose)?,
            GtCommands::Sync { args } => gt_cmd::run_sync(&args, cli.verbose)?,
            GtCommands::Restack { args } => gt_cmd::run_restack(&args, cli.verbose)?,
            GtCommands::Create { args } => gt_cmd::run_create(&args, cli.verbose)?,
            GtCommands::Branch { args } => gt_cmd::run_branch(&args, cli.verbose)?,
            GtCommands::Other(args) => gt_cmd::run_other(&args, cli.verbose)?,
        },

        Commands::GolangciLint { args } => golangci_cmd::run(&args, cli.verbose)?,

        Commands::Gradlew { args } => gradlew_cmd::run(&args, cli.verbose)?,

        Commands::Mvn { args } => mvn_cmd::run(&args, cli.verbose)?,

        Commands::Mvnd { args } => mvn_cmd::run_daemon(&args, cli.verbose)?,

        Commands::HookAudit { since } => {
            hooks::hook_audit_cmd::run(since, cli.verbose)?;
            0
        }

        Commands::Hook { command } => match command {
            HookCommands::Claude => {
                hooks::hook_cmd::run_claude()?;
                0
            }
            HookCommands::Trae => {
                hooks::hook_cmd::run_trae()?;
                0
            }
            HookCommands::Codex => {
                hooks::hook_cmd::run_codex()?;
                0
            }
            HookCommands::Cursor => {
                hooks::hook_cmd::run_cursor()?;
                0
            }
            HookCommands::Gemini => {
                hooks::hook_cmd::run_gemini()?;
                0
            }
            HookCommands::Copilot => {
                hooks::hook_cmd::run_copilot()?;
                0
            }
            HookCommands::Droid => {
                hooks::hook_cmd::run_droid()?;
                0
            }
            HookCommands::Antigravity => {
                hooks::hook_cmd::run_antigravity()?;
                0
            }
            HookCommands::Vibe => {
                hooks::hook_cmd::run_vibe()?;
                0
            }
            HookCommands::Opencode { agent, args } => {
                hooks::hook_cmd::run_opencode(&args.join(" "), agent.as_deref())?;
                0
            }
            HookCommands::Check { agent, command } => {
                // Answers the same question the hooks answer, through the same
                // decision (`hooks::decision`) — not just "does a rewrite rule
                // match?". Checking the rule alone reported a rewrite for
                // command substitutions, file redirects and heredocs that both
                // hook paths refuse to touch, which is the opposite of what a
                // diagnostic is for.
                use crate::hooks::decision::{AgentPath, HookDecision};
                let raw = command.join(" ");
                // Answer for the agent that was asked about. Agents differ both
                // in whose permission rules their hook reads and in how it
                // decides -- see `AgentPath` -- so one hard-coded answer would
                // misdescribe the very hook being diagnosed.
                let Some(path) = AgentPath::from_agent(&agent) else {
                    return Ok(2);
                };
                match path.decide(&raw) {
                    HookDecision::AllowRewrite(rewritten)
                    | HookDecision::AskRewrite(rewritten, _) => {
                        println!("{}", rewritten);
                        0
                    }
                    HookDecision::Deny => {
                        eprintln!("Denied by a permission rule: {}", raw);
                        1
                    }
                    HookDecision::Defer => {
                        eprintln!("No rewrite for: {}", raw);
                        1
                    }
                }
            }
        },

        Commands::Rewrite { args } => {
            let cmd = args.join(" ");
            hooks::rewrite_cmd::run(&cmd)?;
            0
        }

        Commands::Pipe {
            filter,
            passthrough,
        } => {
            pipe_cmd::run(filter.as_deref(), passthrough)?;
            0
        }

        Commands::Run {
            command,
            shell,
            args,
        } => {
            if command
                .as_deref()
                .is_none_or(|script| script.trim().is_empty())
                && args.is_empty()
            {
                0
            } else {
                let (launch, description, program) = match command {
                    Some(script) => (
                        core::shell::shell_command(&script, shell.as_deref())
                            .context("Failed to prepare run shell command")?,
                        format!("shell command: {script}"),
                        core::shell::program_name(&[], shell.as_deref()).to_string(),
                    ),
                    None => (
                        core::shell::direct_command(&args)
                            .context("Failed to prepare direct run command")?,
                        core::shell::display_command(&args),
                        core::shell::program_name(&args, None).to_string(),
                    ),
                };
                match launch {
                    core::shell::Launch::Ready(mut prepared) => match prepared.status() {
                        Ok(status) => core::utils::exit_code_from_status(&status, "run"),
                        Err(error) => {
                            let error = anyhow::Error::new(error)
                                .context(format!("Failed to execute {description}"));
                            match core::shell::spawn_failure(&program, &error) {
                                Some(outcome) => {
                                    eprint!("{}", outcome.message);
                                    outcome.code
                                }
                                None => return Err(error),
                            }
                        }
                    },
                    // `rtk run` is a raw passthrough, so it reports a program it
                    // cannot run the way a shell does: the message on stderr and
                    // the shell's own exit code.
                    core::shell::Launch::Unrunnable(outcome) => {
                        eprint!("{}", outcome.message);
                        outcome.code
                    }
                }
            }
        }

        Commands::Recall {
            hash,
            full,
            from,
            lines,
            grep,
            list,
        } => core::retriever::run_recall(core::retriever::RecallArgs {
            hash: hash.as_deref(),
            full,
            from,
            lines,
            grep: grep.as_deref(),
            list,
        })?,

        Commands::Bypass { args } => {
            use crate::core::utils::ChildArgExt;
            use std::io::{Read, Write};
            use std::process::Stdio;
            use std::sync::atomic::{AtomicU32, Ordering};
            use std::thread;

            if args.is_empty() {
                anyhow::bail!(
                    "bypass requires a command to execute\nUsage: rtk bypass <command> [args...]"
                );
            }

            let timer = core::tracking::TimedExecution::start();

            // If a single quoted arg contains spaces, split it respecting quotes (#388).
            // e.g. rtk bypass 'head -50 file.php' → cmd=head, args=["-50", "file.php"]
            // e.g. rtk bypass 'git log --format="%H %s"' → cmd=git, args=["log", "--format=%H %s"]
            let (cmd_name, cmd_args): (String, Vec<String>) = if args.len() == 1 {
                let full = args[0].to_string_lossy();
                let parts = shell_split(&full);
                if parts.len() > 1 {
                    (parts[0].clone(), parts[1..].to_vec())
                } else {
                    (full.into_owned(), vec![])
                }
            } else {
                (
                    args[0].to_string_lossy().into_owned(),
                    args[1..]
                        .iter()
                        .map(|s| s.to_string_lossy().into_owned())
                        .collect(),
                )
            };

            if cli.verbose > 0 {
                eprintln!("Bypass mode: {} {}", cmd_name, cmd_args.join(" "));
            }

            // ISSUE #897: Kill bypass child on SIGINT/SIGTERM to prevent orphan
            // processes. Drop-based ChildGuard doesn't run on signals with
            // panic=abort, so we register a signal handler that kills the child
            // PID stored in this atomic.
            static BYPASS_CHILD_PID: AtomicU32 = AtomicU32::new(0);

            #[cfg(unix)]
            #[allow(unsafe_code)]
            {
                unsafe extern "C" fn handle_signal(sig: libc::c_int) {
                    let pid = BYPASS_CHILD_PID.load(Ordering::SeqCst);
                    if pid != 0 {
                        // nosemgrep: unsafe-block
                        unsafe {
                            libc::kill(pid as libc::pid_t, libc::SIGTERM);
                            libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), 0);
                        }
                    }
                    // nosemgrep: unsafe-block
                    unsafe {
                        libc::signal(sig, libc::SIG_DFL);
                        libc::raise(sig);
                    }
                }
                // nosemgrep: unsafe-block
                unsafe {
                    libc::signal(
                        libc::SIGINT,
                        handle_signal as *const () as libc::sighandler_t,
                    );
                    libc::signal(
                        libc::SIGTERM,
                        handle_signal as *const () as libc::sighandler_t,
                    );
                }
            }

            struct ChildGuard(Option<std::process::Child>);
            impl Drop for ChildGuard {
                fn drop(&mut self) {
                    if let Some(mut child) = self.0.take() {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                    BYPASS_CHILD_PID.store(0, Ordering::SeqCst);
                }
            }

            let mut child = ChildGuard(Some(
                core::utils::resolved_command(cmd_name.as_ref())
                    .child_args(&cmd_args)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .context(format!("Failed to execute command: {}", cmd_name))?,
            ));

            // Store child PID for signal handler before anything can fail
            if let Some(ref inner) = child.0 {
                BYPASS_CHILD_PID.store(inner.id(), Ordering::SeqCst);
            }

            let inner = child.0.as_mut().context("Child process missing")?;
            let stdout_pipe = inner
                .stdout
                .take()
                .context("Failed to capture child stdout")?;
            let stderr_pipe = inner
                .stderr
                .take()
                .context("Failed to capture child stderr")?;

            const CAP: usize = 1_048_576;

            let stdout_handle = thread::spawn(move || -> std::io::Result<Vec<u8>> {
                let mut reader = stdout_pipe;
                let mut captured = Vec::new();
                let mut buf = [0u8; 8192];

                loop {
                    let count = reader.read(&mut buf)?;
                    if count == 0 {
                        break;
                    }
                    if captured.len() < CAP {
                        let take = count.min(CAP - captured.len());
                        captured.extend_from_slice(&buf[..take]);
                    }
                    let mut out = std::io::stdout().lock();
                    out.write_all(&buf[..count])?;
                    out.flush()?;
                }

                Ok(captured)
            });

            let stderr_handle = thread::spawn(move || -> std::io::Result<Vec<u8>> {
                let mut reader = stderr_pipe;
                let mut captured = Vec::new();
                let mut buf = [0u8; 8192];

                loop {
                    let count = reader.read(&mut buf)?;
                    if count == 0 {
                        break;
                    }
                    if captured.len() < CAP {
                        let take = count.min(CAP - captured.len());
                        captured.extend_from_slice(&buf[..take]);
                    }
                    let mut err = std::io::stderr().lock();
                    err.write_all(&buf[..count])?;
                    err.flush()?;
                }

                Ok(captured)
            });

            let status = child
                .0
                .take()
                .context("Child process missing")?
                .wait()
                .context(format!("Failed waiting for command: {}", cmd_name))?;

            let stdout_bytes = stdout_handle
                .join()
                .map_err(|_| anyhow::anyhow!("stdout streaming thread panicked"))??;
            let stderr_bytes = stderr_handle
                .join()
                .map_err(|_| anyhow::anyhow!("stderr streaming thread panicked"))??;

            let stdout = core::utils::decode_process_output(&stdout_bytes);
            let stderr = core::utils::decode_process_output(&stderr_bytes);
            let full_output = format!("{}{}", stdout, stderr);

            // Track usage (input = output since no filtering)
            let label = proxy_label(&cmd_name, &cmd_args);
            timer.track(
                &label,
                &format!("rtk bypass {label}"),
                &full_output,
                &full_output,
            );

            core::utils::exit_code_from_status(&status, &cmd_name)
        }

        Commands::Trust { list, yes } => {
            hooks::trust::run_trust(list, yes)?;
            0
        }

        Commands::Untrust => {
            hooks::trust::run_untrust()?;
            0
        }

        Commands::Verify {
            filter,
            require_all,
        } => {
            if filter.is_some() {
                // Filter-specific mode: run only that filter's tests
                hooks::verify_cmd::run(filter, require_all)?;
            } else {
                // Default or --require-all: always run integrity check first
                hooks::integrity::run_verify(cli.verbose)?;
                hooks::verify_cmd::run(None, require_all)?;
            }
            0
        }
    };

    Ok(code)
}

/// Returns true for commands that are invoked via the hook pipeline
/// (i.e., commands that process rewritten shell commands).
/// Meta commands (init, gain, verify, etc.) are excluded because
/// they are run directly by the user, not through the hook.
/// Returns true for commands that go through the hook pipeline
/// and therefore require integrity verification.
///
/// SECURITY: whitelist pattern — new commands are NOT integrity-checked
/// until explicitly added here. A forgotten command fails open (no check)
/// rather than creating false confidence about what's protected.
fn is_operational_command(cmd: &Commands) -> bool {
    matches!(
        cmd,
        Commands::Ls { .. }
            | Commands::Tree { .. }
            | Commands::Read { .. }
            | Commands::Smart { .. }
            | Commands::Git { .. }
            | Commands::Gh { .. }
            | Commands::Glab { .. }
            | Commands::Aws { .. }
            | Commands::Psql { .. }
            | Commands::Pnpm { .. }
            | Commands::Err { .. }
            | Commands::Test { .. }
            | Commands::Json { .. }
            | Commands::Deps { .. }
            | Commands::Env { .. }
            | Commands::Find { .. }
            | Commands::Diff { .. }
            | Commands::Log { .. }
            | Commands::Dotnet { .. }
            | Commands::Docker { .. }
            | Commands::Kubectl { .. }
            | Commands::Oc { .. }
            | Commands::Summary { .. }
            | Commands::Grep { .. }
            | Commands::Rg { .. }
            | Commands::AstGrep { .. }
            | Commands::Wget { .. }
            | Commands::Wc { .. }
            | Commands::Jest { .. }
            | Commands::Vitest { .. }
            | Commands::Ctest { .. }
            | Commands::Prisma { .. }
            | Commands::Tsc { .. }
            | Commands::Next { .. }
            | Commands::Nix { .. }
            | Commands::Ng { .. }
            | Commands::Lint { .. }
            | Commands::Prettier { .. }
            | Commands::Playwright { .. }
            | Commands::Cargo { .. }
            | Commands::Npm { .. }
            | Commands::Npx { .. }
            | Commands::Curl { .. }
            | Commands::Ruff { .. }
            | Commands::Sqlfluff { .. }
            | Commands::Pytest { .. }
            | Commands::Mypy { .. }
            | Commands::Php { .. }
            | Commands::Phpunit { .. }
            | Commands::Phpstan { .. }
            | Commands::Pest { .. }
            | Commands::Paratest { .. }
            | Commands::Ecs { .. }
            | Commands::Pint { .. }
            | Commands::Phpt { .. }
            | Commands::Rake { .. }
            | Commands::Rubocop { .. }
            | Commands::Rspec { .. }
            | Commands::Pip { .. }
            | Commands::Uv { .. }
            | Commands::Go { .. }
            | Commands::Gradlew { .. }
            | Commands::Mvn { .. }
            | Commands::Mvnd { .. }
            | Commands::Sbt { .. }
            | Commands::GolangciLint { .. }
            | Commands::Gt { .. }
            | Commands::Bun { .. }
            | Commands::Bunx { .. }
            | Commands::Deno { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::test_isolation;
    use std::cell::Cell;

    #[test]
    fn test_cargo_cli_preserves_global_options_and_separators() {
        for args in [
            vec!["+stable", "--locked", "check"],
            vec!["--config", "check", "test", "--", "--nocapture"],
            vec![
                "+nightly",
                "-Z",
                "unstable-options",
                "-C",
                "some path",
                "check",
            ],
            vec!["+stable", "--help"],
            vec!["--", "check"],
            vec!["--", "--", "check"],
            vec!["check", "--", "--nocapture"],
        ] {
            let cli = try_parse_cli_from(["rtk", "cargo"].into_iter().chain(args.iter().copied()))
                .unwrap();
            let Commands::Cargo { args: parsed } = cli.command else {
                panic!("expected cargo")
            };
            assert_eq!(parsed, args.iter().map(OsString::from).collect::<Vec<_>>());
        }
    }

    #[test]
    fn test_jest_and_vitest_get_the_hook_integrity_check() {
        for framework in ["jest", "vitest"] {
            let cli = Cli::try_parse_from(["rtk", framework, "src/a.test.js"])
                .expect("rtk <framework> <path> parses");
            assert!(is_operational_command(&cli.command), "{framework}");
        }
    }

    #[test]
    fn test_hook_rewritten_commands_get_the_hook_integrity_check() {
        let commands: &[&[&str]] = &[
            &["aws", "s3", "ls"],
            &["psql", "-c", "select 1"],
            &["wc", "-l", "src/lib.rs"],
            &["mypy", "src"],
            &["gradlew", "build"],
            &["mvn", "test"],
            &["mvnd", "test"],
        ];

        for args in commands {
            let mut argv = vec!["rtk"];
            argv.extend_from_slice(args);
            let cli = Cli::try_parse_from(argv).expect("hook-rewritten command parses");
            assert!(
                is_operational_command(&cli.command),
                "{} must receive the hook-integrity check",
                args[0]
            );
        }
    }

    #[test]
    fn proxy_label_quotes_the_program_like_the_fallback() {
        let argv = vec!["/p/My Tools/run".to_string(), "x".to_string()];
        assert_eq!(proxy_label(&argv[0], &argv[1..]), "'/p/My Tools/run' x");
        // run_fallback records display_command over the whole argv.
        assert_eq!(
            proxy_label(&argv[0], &argv[1..]),
            core::shell::display_command(&argv)
        );
        assert_eq!(proxy_label("echo", &[]), "echo");
        assert_eq!(proxy_label("FOO=1", &["x".to_string()]), "'FOO=1' x");
    }

    #[test]
    fn test_git_commit_single_message() {
        let cli = try_parse_cli_from(["rtk", "git", "commit", "-m", "fix: typo"]).unwrap();
        match cli.command {
            Commands::Git {
                command: GitCommands::Commit { args },
                ..
            } => {
                assert_eq!(args, vec!["-m", "fix: typo"]);
            }
            _ => panic!("Expected Git Commit command"),
        }
    }

    #[test]
    fn test_git_commit_multiple_messages() {
        let cli = try_parse_cli_from([
            "rtk",
            "git",
            "commit",
            "-m",
            "feat: add support",
            "-m",
            "Body paragraph here.",
        ])
        .unwrap();
        match cli.command {
            Commands::Git {
                command: GitCommands::Commit { args },
                ..
            } => {
                assert_eq!(
                    args,
                    vec!["-m", "feat: add support", "-m", "Body paragraph here."]
                );
            }
            _ => panic!("Expected Git Commit command"),
        }
    }

    // #327: git commit -am "msg" was rejected by Clap
    #[test]
    fn test_git_commit_am_flag() {
        let cli = try_parse_cli_from(["rtk", "git", "commit", "-am", "quick fix"]).unwrap();
        match cli.command {
            Commands::Git {
                command: GitCommands::Commit { args },
                ..
            } => {
                assert_eq!(args, vec!["-am", "quick fix"]);
            }
            _ => panic!("Expected Git Commit command"),
        }
    }

    #[test]
    fn test_git_commit_amend() {
        let cli = try_parse_cli_from(["rtk", "git", "commit", "--amend", "-m", "new msg"]).unwrap();
        match cli.command {
            Commands::Git {
                command: GitCommands::Commit { args },
                ..
            } => {
                assert_eq!(args, vec!["--amend", "-m", "new msg"]);
            }
            _ => panic!("Expected Git Commit command"),
        }
    }

    #[test]
    fn test_git_global_options_parsing() {
        let cli = try_parse_cli_from(["rtk", "git", "--no-pager", "--no-optional-locks", "status"])
            .unwrap();
        match cli.command {
            Commands::Git {
                no_pager,
                no_optional_locks,
                bare,
                literal_pathspecs,
                ..
            } => {
                assert!(no_pager);
                assert!(no_optional_locks);
                assert!(!bare);
                assert!(!literal_pathspecs);
            }
            _ => panic!("Expected Git command"),
        }
    }

    #[test]
    fn test_pnpm_recursive_install_parsing() {
        // The rewriter emits `rtk pnpm -r install` for `pnpm -r install`; it must parse
        // to Install with recursive=true (not error, not Other) so `-r` is forwarded.
        let cli = try_parse_cli_from(["rtk", "pnpm", "-r", "install"]).unwrap();
        match cli.command {
            Commands::Pnpm {
                recursive,
                workspace_root,
                command,
                ..
            } => {
                assert!(recursive);
                assert!(!workspace_root);
                assert!(matches!(command, PnpmCommands::Install { .. }));
            }
            _ => panic!("Expected Pnpm command"),
        }
    }

    #[test]
    fn test_pnpm_workspace_root_filter_install_parsing() {
        let cli = try_parse_cli_from(["rtk", "pnpm", "-w", "--filter", "@app", "install"]).unwrap();
        match cli.command {
            Commands::Pnpm {
                filter,
                recursive,
                workspace_root,
                command,
            } => {
                assert!(!recursive);
                assert!(workspace_root);
                assert_eq!(filter, vec!["@app".to_string()]);
                assert!(matches!(command, PnpmCommands::Install { .. }));
            }
            _ => panic!("Expected Pnpm command"),
        }
    }

    #[test]
    fn test_git_commit_long_flag_multiple() {
        let cli = try_parse_cli_from([
            "rtk",
            "git",
            "commit",
            "--message",
            "title",
            "--message",
            "body",
            "--message",
            "footer",
        ])
        .unwrap();
        match cli.command {
            Commands::Git {
                command: GitCommands::Commit { args },
                ..
            } => {
                assert_eq!(
                    args,
                    vec![
                        "--message",
                        "title",
                        "--message",
                        "body",
                        "--message",
                        "footer"
                    ]
                );
            }
            _ => panic!("Expected Git Commit command"),
        }
    }

    #[test]
    fn test_try_parse_valid_git_status() {
        let result = try_parse_cli_from(["rtk", "git", "status"]);
        assert!(result.is_ok(), "git status should parse successfully");
    }

    #[test]
    fn test_try_parse_init_agent_hermes() {
        let cli = try_parse_cli_from(["rtk", "init", "--agent", "hermes"]).unwrap();
        match cli.command {
            Commands::Init { agent, .. } => {
                assert_eq!(agent, Some(AgentTarget::Hermes));
            }
            _ => panic!("Expected Init command"),
        }
    }

    #[test]
    fn test_try_parse_init_agent_trae_and_uninstall() {
        let cli = try_parse_cli_from(["rtk", "init", "--agent", "trae", "--uninstall"]).unwrap();
        match cli.command {
            Commands::Init {
                agent, uninstall, ..
            } => {
                assert_eq!(agent, Some(AgentTarget::Trae));
                assert!(uninstall);
            }
            _ => panic!("Expected Init command"),
        }
    }

    #[test]
    fn test_try_parse_kubectl_get_alias() {
        let cli = try_parse_cli_from(["rtk", "kubectl", "get", "pods", "-n", "default"]).unwrap();

        match cli.command {
            Commands::Kubectl {
                global,
                command: KubectlCommands::Get { args },
            } => {
                assert!(global.to_args().is_empty());
                assert_eq!(args, vec!["pods", "-n", "default"]);
            }
            _ => panic!("Expected Kubectl Get command"),
        }
    }

    #[test]
    fn test_try_parse_oc_get() {
        let cli = try_parse_cli_from(["rtk", "oc", "get", "pods", "-n", "default"]).unwrap();

        match cli.command {
            Commands::Oc {
                command: OcCommands::Get { args },
            } => assert_eq!(args, vec!["pods", "-n", "default"]),
            _ => panic!("Expected Oc Get command"),
        }
    }

    #[test]
    fn test_try_parse_oc_other() {
        let cli = try_parse_cli_from(["rtk", "oc", "new-project", "test"]).unwrap();

        match cli.command {
            Commands::Oc {
                command: OcCommands::Other(_),
            } => {}
            _ => panic!("Expected Oc Other command"),
        }
    }

    #[test]
    fn test_try_parse_grep_dash_m_is_max_count() {
        // Regression: `-m` is GNU grep's --max-count, not RTK's --max. It must
        // parse (not consume the pattern), keep `max` at its default, and reach
        // extra_args so it is forwarded to grep as a real --max-count.
        let cli = try_parse_cli_from(["rtk", "grep", "-m", "5", "pattern", "file"]).unwrap();

        match cli.command {
            Commands::Grep {
                max, extra_args, ..
            } => {
                assert_eq!(max, 200, "max must stay at its default, not consume `-m`");
                assert_eq!(extra_args, vec!["-m", "5", "pattern", "file"]);
            }
            _ => panic!("Expected Grep command"),
        }
    }

    #[test]
    fn test_try_parse_init_agent_hermes_uninstall() {
        let cli = try_parse_cli_from(["rtk", "init", "--agent", "hermes", "--uninstall"]).unwrap();
        match cli.command {
            Commands::Init {
                agent, uninstall, ..
            } => {
                assert_eq!(agent, Some(AgentTarget::Hermes));
                assert!(uninstall);
            }
            _ => panic!("Expected Init command"),
        }
    }

    #[test]
    fn test_init_uninstall_dispatch_routes_hermes_to_hermes_cleanup() {
        let hermes_called = Cell::new(false);
        let standard_called = Cell::new(false);
        let ctx = hooks::init::InitContext {
            verbose: 2,
            dry_run: true,
            ..Default::default()
        };

        let result = uninstall_init_dispatch(
            Some(AgentTarget::Hermes),
            true,
            false,
            false,
            hooks::init::PatchMode::Ask,
            ctx,
            |ctx| {
                hermes_called.set(true);
                assert_eq!(ctx.verbose, 2);
                assert!(ctx.dry_run);
                Ok(())
            },
            |_, _, _, _, _, _, _, _| {
                standard_called.set(true);
                Ok(0)
            },
        );

        assert!(result.is_ok());
        assert!(hermes_called.get());
        assert!(!standard_called.get());
    }

    #[test]
    fn test_try_parse_init_agent_omp() {
        let cli = try_parse_cli_from(["rtk", "init", "--agent", "omp"]).unwrap();
        match cli.command {
            Commands::Init { agent, .. } => {
                assert_eq!(agent, Some(AgentTarget::Omp));
            }
            _ => panic!("Expected Init command"),
        }
    }

    #[test]
    fn test_try_parse_init_agent_omp_uninstall() {
        let cli = try_parse_cli_from(["rtk", "init", "--uninstall", "--agent", "omp", "--global"])
            .unwrap();
        match cli.command {
            Commands::Init {
                uninstall,
                agent,
                global,
                ..
            } => {
                assert!(uninstall);
                assert_eq!(agent, Some(AgentTarget::Omp));
                assert!(global);
            }
            _ => panic!("Expected Init command"),
        }
    }

    #[test]
    fn test_init_uninstall_dispatch_routes_omp_to_standard_cleanup() {
        let hermes_called = Cell::new(false);
        let standard_called = Cell::new(false);
        let ctx = hooks::init::InitContext::default();

        let result = uninstall_init_dispatch(
            Some(AgentTarget::Omp),
            true,
            false,
            false,
            hooks::init::PatchMode::Auto,
            ctx,
            |_c| {
                hermes_called.set(true);
                Ok(())
            },
            |global, _, _, _, _, omp, patch_mode, _| {
                standard_called.set(true);
                assert!(global);
                assert!(omp);
                assert_eq!(patch_mode, hooks::init::PatchMode::Auto);
                Ok(0)
            },
        );

        assert!(result.is_ok());
        assert!(!hermes_called.get());
        assert!(standard_called.get());
    }

    #[test]
    fn test_try_parse_help_is_display_help() {
        match try_parse_cli_from(["rtk", "--help"]) {
            Err(e) => assert_eq!(e.kind(), ErrorKind::DisplayHelp),
            Ok(_) => panic!("Expected DisplayHelp error"),
        }
    }

    #[test]
    fn test_try_parse_version_is_display_version() {
        match try_parse_cli_from(["rtk", "--version"]) {
            Err(e) => assert_eq!(e.kind(), ErrorKind::DisplayVersion),
            Ok(_) => panic!("Expected DisplayVersion error"),
        }
    }

    #[test]
    fn test_try_parse_unknown_subcommand_is_error() {
        match try_parse_cli_from(["rtk", "nonexistent-command"]) {
            Err(e) => assert!(!matches!(
                e.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            )),
            Ok(_) => panic!("Expected parse error for unknown subcommand"),
        }
    }

    #[test]
    fn test_dash_d_routes_to_native_test_expression() {
        let command = vec!["-d".to_string(), "graphify-out".to_string()];
        assert!(is_native_test_expression(&command));
    }

    #[test]
    fn test_bang_before_command_is_not_a_native_expression() {
        let command = vec!["!".to_string(), "false".to_string()];
        assert!(!is_native_test_expression(&command));
    }

    #[test]
    fn test_bang_before_operator_is_a_native_expression() {
        let command = vec!["!".to_string(), "-d".to_string(), "dir".to_string()];
        assert!(is_native_test_expression(&command));
    }

    #[test]
    fn test_cargo_test_stays_test_runner() {
        let command = vec!["cargo".to_string(), "test".to_string()];
        assert!(!is_native_test_expression(&command));
    }

    #[test]
    fn test_try_parse_git_with_dash_c_succeeds() {
        let result = try_parse_cli_from(["rtk", "git", "-C", "/path", "status"]);
        assert!(
            result.is_ok(),
            "git -C /path status should parse successfully"
        );
        if let Ok(cli) = result {
            match cli.command {
                Commands::Git { directory, .. } => {
                    assert_eq!(directory, vec!["/path"]);
                }
                _ => panic!("Expected Git command"),
            }
        }
    }

    #[test]
    fn test_k8s_alias_all_namespace_spellings() {
        for tool in ["kubectl", "oc"] {
            for resource in ["pods", "services"] {
                for flag in ["-A", "--all-namespaces", "--all"] {
                    let cli = Cli::try_parse_from(["rtk", tool, resource, flag])
                        .unwrap_or_else(|err| panic!("{tool} {resource} {flag}: {err}"));
                    match cli.command {
                        Commands::Kubectl {
                            command:
                                KubectlCommands::Pods { all, .. }
                                | KubectlCommands::Services { all, .. },
                            ..
                        }
                        | Commands::Oc {
                            command: OcCommands::Pods { all, .. } | OcCommands::Services { all, .. },
                        } => assert!(all),
                        _ => panic!("Expected a Kubernetes resource alias"),
                    }
                }
            }
        }
    }

    #[test]
    fn test_kubectl_rewrite_whitelist_parses_as_aliases() {
        use discover::registry::{
            KUBECTL_ALIAS_FLAGS, KUBECTL_ALIAS_VALUE_FLAGS, KUBECTL_ALIAS_VALUE_PREFIXES,
            rewrite_command,
        };

        let cases = KUBECTL_ALIAS_FLAGS
            .iter()
            .map(|flag| vec![flag.to_string()])
            .chain(
                KUBECTL_ALIAS_VALUE_FLAGS
                    .iter()
                    .map(|flag| vec![flag.to_string(), "value".to_string()]),
            )
            .chain(
                KUBECTL_ALIAS_VALUE_PREFIXES
                    .iter()
                    .map(|prefix| vec![format!("{prefix}value")]),
            );
        for args in cases {
            for resource in ["pods", "services"] {
                let command = format!("kubectl get {resource} {}", args.join(" "));
                let rewritten = rewrite_command(&command, &[], &[])
                    .expect("Whitelisted flags must be rewritten");
                assert_eq!(
                    rewritten,
                    format!("rtk kubectl {resource} {}", args.join(" "))
                );
                let cli = Cli::try_parse_from(rewritten.split_whitespace())
                    .unwrap_or_else(|err| panic!("{rewritten}: {err}"));
                match (resource, cli.command) {
                    (
                        "pods",
                        Commands::Kubectl {
                            command: KubectlCommands::Pods { .. },
                            ..
                        },
                    )
                    | (
                        "services",
                        Commands::Kubectl {
                            command: KubectlCommands::Services { .. },
                            ..
                        },
                    ) => {}
                    _ => panic!("Rewrite must parse as the resource alias"),
                }
            }
        }
    }

    #[test]
    fn test_kubectl_rewrite_repeated_flags_preserves_get() {
        for resource in ["pods", "services"] {
            for args in [
                "--context prod --context dev",
                "--kubeconfig=a --kubeconfig b",
                "--as admin --as=other",
                "-n first --namespace=second",
                "--namespace first -n second",
                "-l app=a --selector=app=b",
                "-A --all-namespaces",
            ] {
                let command = format!("kubectl get {resource} {args}");
                let rewritten = discover::registry::rewrite_command(&command, &[], &[])
                    .expect("Repeated flags must retain the generic get path");
                assert_eq!(rewritten, format!("rtk {command}"));
                let cli = Cli::try_parse_from(rewritten.split_whitespace())
                    .expect("Generic get must accept repeated flags");
                assert!(matches!(
                    cli.command,
                    Commands::Kubectl {
                        command: KubectlCommands::Get { .. },
                        ..
                    }
                ));
            }
        }
    }

    #[test]
    fn test_kubectl_alias_args_forward_globals_and_selector() {
        for resource in ["pods", "services"] {
            for all in [false, true] {
                let mut input = vec![
                    "rtk",
                    "kubectl",
                    resource,
                    "--context",
                    "prod",
                    "--kubeconfig",
                    "/tmp/kube.conf",
                    "-n",
                    "default",
                    "--as",
                    "admin",
                    "-l",
                    "app=web",
                ];
                if all {
                    input.push("-A");
                }
                let cli = Cli::try_parse_from(input).expect("Alias arguments must parse");
                let args = match cli.command {
                    Commands::Kubectl {
                        global,
                        command:
                            KubectlCommands::Pods { selector, all, .. }
                            | KubectlCommands::Services { selector, all, .. },
                    } => build_kubectl_alias_args(resource, &global, selector, all, vec![])
                        .filtered_args(),
                    _ => panic!("Expected a kubectl alias"),
                };
                let mut expected = vec!["--context", "prod", "--kubeconfig", "/tmp/kube.conf"];
                if !all {
                    expected.extend(["-n", "default"]);
                }
                expected.extend(["--as", "admin", "-l", "app=web"]);
                if all {
                    expected.push("-A");
                }
                assert_eq!(args, expected, "{resource}, all={all}");
            }
        }
    }

    #[test]
    fn test_kubectl_alias_args_empty() {
        let global = KubectlGlobalArgs {
            context: None,
            kubeconfig: None,
            namespace: None,
            impersonate: None,
        };
        assert!(
            build_kubectl_alias_args("pods", &global, None, false, vec![])
                .filtered_args()
                .is_empty()
        );
    }

    #[test]
    fn test_kubectl_pods_context() {
        let cli =
            Cli::try_parse_from(["rtk", "kubectl", "--context", "my-cluster", "pods"]).unwrap();
        match cli.command {
            Commands::Kubectl {
                global,
                command: KubectlCommands::Pods { selector, all, .. },
            } => {
                assert_eq!(global.context.as_deref(), Some("my-cluster"));
                assert!(selector.is_none());
                assert!(!all);
                let args = global.to_args();
                assert_eq!(args, vec!["--context", "my-cluster"]);
            }
            _ => panic!("Expected Kubectl Pods command"),
        }
    }

    #[test]
    fn test_kubectl_options_require_values() {
        for option in ["--context", "--kubeconfig", "--namespace", "--as"] {
            let result = Cli::try_parse_from(["rtk", "kubectl", "pods", option]);
            assert!(result.is_err(), "{option} should require a value");
        }
    }

    #[test]
    fn test_kubectl_global_args_work_before_and_after_subcommand() {
        for args in [
            ["rtk", "kubectl", "--context", "prod", "pods"],
            ["rtk", "kubectl", "pods", "--context", "prod"],
        ] {
            let cli = Cli::try_parse_from(args).expect("kubectl global args should parse");
            match cli.command {
                Commands::Kubectl {
                    global,
                    command: KubectlCommands::Pods { .. },
                } => assert_eq!(global.context.as_deref(), Some("prod")),
                _ => panic!("Expected Kubectl Pods command"),
            }
        }
    }

    #[test]
    fn test_kubectl_all_namespaces_omits_namespace() {
        let global = KubectlGlobalArgs {
            context: Some("prod".into()),
            kubeconfig: None,
            namespace: Some("default".into()),
            impersonate: None,
        };

        assert_eq!(
            build_kubectl_alias_args("pods", &global, None, true, vec![]).filtered_args(),
            vec!["--context", "prod", "-A"]
        );
    }

    #[test]
    fn test_kubectl_get_flag_first_keeps_output_value_together() {
        let cli = Cli::try_parse_from([
            "rtk", "kubectl", "get", "-n", "staging", "-o", "wide", "pods",
        ])
        .expect("flag-first get parses");
        match cli.command {
            Commands::Kubectl {
                global,
                command: KubectlCommands::Get { args },
            } => {
                assert_eq!(
                    build_kubectl_get_args(&global, args),
                    ["-o", "wide", "pods", "-n", "staging"],
                );
            }
            _ => panic!("Expected kubectl get"),
        }
    }

    #[test]
    fn test_kubectl_get_without_resource_forwards_globals() {
        let cli = Cli::try_parse_from(["rtk", "kubectl", "--context", "x", "get"])
            .expect("get without resource parses");
        match cli.command {
            Commands::Kubectl {
                global,
                command: KubectlCommands::Get { args },
            } => {
                assert_eq!(build_kubectl_get_args(&global, args), ["--context", "x"]);
            }
            _ => panic!("Expected kubectl get"),
        }
    }

    #[test]
    fn test_build_kubectl_get_args_keeps_resource_and_flag_values_together() {
        let global = KubectlGlobalArgs {
            context: Some("prod".into()),
            kubeconfig: None,
            namespace: Some("default".into()),
            impersonate: None,
        };

        assert_eq!(
            build_kubectl_get_args(&global, vec!["pods".into(), "-o".into(), "json".into()]),
            vec!["pods", "-o", "json", "--context", "prod", "-n", "default"]
        );
    }

    #[test]
    fn test_kubectl_get_injects_globals_before_double_dash() {
        let global = KubectlGlobalArgs {
            context: Some("prod".into()),
            kubeconfig: None,
            namespace: None,
            impersonate: None,
        };
        assert_eq!(
            build_kubectl_get_args(&global, vec!["pods".into(), "--".into(), "literal".into()]),
            ["pods", "--context", "prod", "--", "literal"],
        );
    }

    #[test]
    fn test_kubectl_logs_forwards_actual_argument_vector() {
        let cli = Cli::try_parse_from([
            "rtk",
            "kubectl",
            "logs",
            "my-pod",
            "-n",
            "staging",
            "--context",
            "dev",
            "-c",
            "app",
        ])
        .expect("logs with globals and container parses");
        match cli.command {
            Commands::Kubectl {
                global,
                command: KubectlCommands::Logs { pod, container },
            } => {
                assert_eq!(
                    build_kubectl_logs_args(&global, pod, container),
                    ["my-pod", "--context", "dev", "-n", "staging", "-c", "app"],
                );
            }
            _ => panic!("Expected kubectl logs"),
        }
    }

    #[test]
    fn test_build_kubectl_passthrough_args_forwards_globals() {
        let global = KubectlGlobalArgs {
            context: Some("prod".into()),
            kubeconfig: None,
            namespace: None,
            impersonate: Some("admin".into()),
        };

        assert_eq!(
            build_kubectl_passthrough_args(
                &global,
                vec![OsString::from("describe"), OsString::from("pod")]
            ),
            vec!["--context", "prod", "--as", "admin", "describe", "pod"]
        );
    }

    #[test]
    fn test_gain_failures_flag_parses() {
        let result = try_parse_cli_from(["rtk", "gain", "--failures"]);
        assert!(result.is_ok());
        if let Ok(cli) = result {
            match cli.command {
                Commands::Gain(gain) => assert!(gain.failures),
                _ => panic!("Expected Gain command"),
            }
        }
    }

    #[test]
    fn test_kubectl_pods_all_global_args() {
        let cli = Cli::try_parse_from([
            "rtk",
            "kubectl",
            "pods",
            "--context",
            "prod",
            "--kubeconfig",
            "/tmp/kube.conf",
            "-n",
            "default",
            "-l",
            "app=web",
            "--as",
            "admin",
            "--all-namespaces",
        ])
        .unwrap();
        match cli.command {
            Commands::Kubectl {
                global,
                command: KubectlCommands::Pods { selector, all, .. },
            } => {
                assert_eq!(global.context.as_deref(), Some("prod"));
                assert_eq!(global.kubeconfig.as_deref(), Some("/tmp/kube.conf"));
                assert_eq!(global.namespace.as_deref(), Some("default"));
                assert_eq!(selector.as_deref(), Some("app=web"));
                assert_eq!(global.impersonate.as_deref(), Some("admin"));
                assert!(all);
                let args = global.to_args();
                assert!(args.contains(&"--context".to_string()));
                assert!(args.contains(&"--kubeconfig".to_string()));
                assert!(args.contains(&"-n".to_string()));
                assert!(!args.contains(&"-l".to_string()));
                assert!(args.contains(&"--as".to_string()));
            }
            _ => panic!("Expected Kubectl Pods command"),
        }
    }

    #[test]
    fn test_gain_failures_short_flag_parses() {
        let result = try_parse_cli_from(["rtk", "gain", "-F"]);
        assert!(result.is_ok());
        if let Ok(cli) = result {
            match cli.command {
                Commands::Gain(gain) => assert!(gain.failures),
                _ => panic!("Expected Gain command"),
            }
        }
    }

    #[test]
    fn test_kubectl_logs_with_namespace() {
        let cli = Cli::try_parse_from([
            "rtk",
            "kubectl",
            "logs",
            "my-pod",
            "-n",
            "staging",
            "--context",
            "dev",
        ])
        .unwrap();
        match cli.command {
            Commands::Kubectl {
                global,
                command: KubectlCommands::Logs { pod, container },
            } => {
                assert_eq!(pod, "my-pod");
                assert_eq!(global.namespace.as_deref(), Some("staging"));
                assert_eq!(global.context.as_deref(), Some("dev"));
                assert!(container.is_none());
            }
            _ => panic!("Expected Kubectl Logs command"),
        }
    }

    #[test]
    fn test_meta_commands_reject_bad_flags() {
        // RTK meta-commands should produce parse errors (not fall through to raw execution).
        // Skip "bypass" because it uses trailing_var_arg (accepts any args by design).
        for cmd in core::constants::RTK_META_COMMANDS {
            if matches!(
                *cmd,
                "bypass"
                    | "proxy"
                    | "run"
                    | "rewrite"
                    | "session"
                    | "err"
                    | "test"
                    | "summary"
                    | "format"
            ) {
                continue; // these use trailing_var_arg (accept any args by design)
            }
            let result = try_parse_cli_from(["rtk", cmd, "--nonexistent-flag-xyz"]);
            assert!(
                result.is_err(),
                "Meta-command '{}' with bad flag should fail to parse",
                cmd
            );
        }
    }

    /// Every subcommand must be in `RTK_META_COMMANDS` (fail closed) or
    /// `PASSTHROUGH` (falls through to the real binary). Fails for any new
    /// command until it's classified.
    #[test]
    fn test_every_subcommand_is_classified() {
        use clap::CommandFactory;

        const PASSTHROUGH: &[&str] = &[
            "ls",
            "tree",
            "read",
            "rg",
            "ast-grep",
            "git",
            "gh",
            "glab",
            "aws",
            "psql",
            "pnpm",
            "env",
            "find",
            "diff",
            "log",
            "dotnet",
            "docker",
            "kubectl",
            "oc",
            "grep",
            "wget",
            "wc",
            "jest",
            "vitest",
            "ctest",
            "prisma",
            "tsc",
            "next",
            "nix",
            "ng",
            "lint",
            "prettier",
            "playwright",
            "cargo",
            "npm",
            "npx",
            "curl",
            "ruff",
            "sqlfluff",
            "pytest",
            "mypy",
            "rake",
            "rubocop",
            "rspec",
            "pip",
            "go",
            "gt",
            "golangci-lint",
            "gradlew",
            "mvn",
            "mvnd",
            "sbt",
            "php",
            "phpunit",
            "phpstan",
            "pest",
            "paratest",
            "ecs",
            "pint",
            "phpt",
            "uv",
            "bun",
            "bunx",
            "deno",
        ];

        let unclassified: Vec<String> = Cli::command()
            .get_subcommands()
            .map(|c| c.get_name().to_string())
            .filter(|name| {
                !core::constants::RTK_META_COMMANDS.contains(&name.as_str())
                    && !PASSTHROUGH.contains(&name.as_str())
            })
            .collect();

        assert!(
            unclassified.is_empty(),
            "unclassified subcommand(s) {:?}: add to RTK_META_COMMANDS (no system \
             binary) or PASSTHROUGH (wraps a real tool)",
            unclassified
        );
    }

    #[test]
    fn test_run_command_with_dash_c() {
        let cli = try_parse_cli_from(["rtk", "run", "-c", "git status && echo done"]).unwrap();
        match cli.command {
            Commands::Run {
                command,
                shell,
                args,
            } => {
                assert_eq!(command, Some("git status && echo done".to_string()));
                assert!(shell.is_none());
                assert!(args.is_empty());
            }
            _ => panic!("Expected Run command"),
        }
    }

    #[test]
    fn test_run_command_positional_args() {
        let cli = try_parse_cli_from(["rtk", "run", "echo", "hello"]).unwrap();
        match cli.command {
            Commands::Run {
                command,
                shell,
                args,
            } => {
                assert!(command.is_none());
                assert!(shell.is_none());
                assert_eq!(args, vec!["echo", "hello"]);
            }
            _ => panic!("Expected Run command"),
        }
    }

    #[test]
    fn test_ctest_help_and_version_passthrough_args() {
        for flag in ["--help", "--version"] {
            let cli = try_parse_cli_from(["rtk", "ctest", flag]).unwrap();
            match cli.command {
                Commands::Ctest { args } => assert_eq!(args, vec![flag]),
                _ => panic!("Expected Ctest command"),
            }
        }
    }

    #[test]
    fn grep_dash_h_reaches_grep() {
        for args in [["-h", "TODO", "a.txt"], ["-hr", "TODO", "dir"]] {
            let cli = try_parse_cli_from(["rtk", "grep"].into_iter().chain(args)).unwrap();
            match cli.command {
                Commands::Grep { extra_args, .. } => assert_eq!(extra_args, args),
                other => panic!("Expected Grep command, got {other:?}"),
            }
        }
    }

    #[test]
    fn wrapper_meta_flags_are_forwarded_verbatim() {
        let cases: &[(&[&str], &[&str])] = &[
            (&["rtk", "ls", "-h"], &["-h"]),
            (&["rtk", "tree", "-h"], &["-h"]),
            (&["rtk", "ls", "--help"], &["--help"]),
            (&["rtk", "wc", "--help"], &["--help"]),
            (&["rtk", "psql", "-h", "localhost"], &["-h", "localhost"]),
            (&["rtk", "ctest", "--version"], &["--version"]),
        ];
        for (argv, expected) in cases {
            let cli = try_parse_cli_from(argv.iter().copied())
                .unwrap_or_else(|e| panic!("{argv:?} should parse, got: {e}"));
            let forwarded = match cli.command {
                Commands::Ls { args } => args,
                Commands::Tree { args } => args,
                Commands::Wc { args } => args,
                Commands::Psql { args } => args,
                Commands::Ctest { args } => args,
                other => panic!("unexpected command for {argv:?}: {other:?}"),
            };
            assert_eq!(forwarded, *expected, "for {argv:?}");
        }
    }

    #[test]
    fn every_wrapper_subcommand_releases_its_meta_flags() {
        fn walk(cmd: &clap::Command, path: &str, misses: &mut Vec<String>) {
            for sub in cmd.get_subcommands() {
                let here = format!("{path} {}", sub.get_name());
                if forwards_to_native_tool(sub) && !sub.is_disable_help_flag_set() {
                    misses.push(here.clone());
                }
                walk(sub, &here, misses);
            }
        }
        let built = {
            let mut c = rtk_command();
            c.build();
            c
        };
        let mut misses = Vec::new();
        for sub in built.get_subcommands() {
            if core::constants::RTK_META_COMMANDS.contains(&sub.get_name()) {
                continue;
            }
            let here = format!("rtk {}", sub.get_name());
            if forwards_to_native_tool(sub) && !sub.is_disable_help_flag_set() {
                misses.push(here.clone());
            }
            walk(sub, &here, &mut misses);
        }
        assert!(
            misses.is_empty(),
            "these wrappers still answer -h/--help themselves: {misses:#?}"
        );
    }

    #[test]
    fn cheap_wrapper_test_matches_clap_built_tree() {
        fn authoritative(cmd: &clap::Command) -> bool {
            cmd.get_positionals().any(|a| a.is_trailing_var_arg_set())
                || cmd.is_allow_external_subcommands_set()
                || cmd.get_subcommands().any(authoritative)
        }
        fn walk(built: &clap::Command, path: &str, disagree: &mut Vec<String>) {
            for sub in built.get_subcommands() {
                // added by clap during build, not part of RTK's surface
                if sub.get_name() == "help" {
                    continue;
                }
                let here = format!("{path} {}", sub.get_name());
                if forwards_to_native_tool(sub) != authoritative(sub) {
                    disagree.push(format!(
                        "{here}: cheap={} authoritative={}",
                        forwards_to_native_tool(sub),
                        authoritative(sub)
                    ));
                }
                walk(sub, &here, disagree);
            }
        }
        let mut built = <Cli as clap::CommandFactory>::command();
        built.build();
        let mut disagree = Vec::new();
        for sub in built.get_subcommands() {
            if core::constants::RTK_META_COMMANDS.contains(&sub.get_name())
                || sub.get_name() == "help"
            {
                continue;
            }
            let here = format!("rtk {}", sub.get_name());
            if forwards_to_native_tool(sub) != authoritative(sub) {
                disagree.push(format!(
                    "{here}: cheap={} authoritative={}",
                    forwards_to_native_tool(sub),
                    authoritative(sub)
                ));
            }
            walk(sub, &here, &mut disagree);
        }
        assert!(
            disagree.is_empty(),
            "wrapper detection disagrees with clap's built tree: {disagree:#?}"
        );
    }

    #[test]
    fn rtk_own_commands_keep_their_help() {
        let root = rtk_command();
        assert!(
            !root.is_disable_help_flag_set(),
            "`rtk --help` must stay RTK's"
        );
        for name in [
            "gain", "init", "proxy", "recall", "verify", "rewrite", "hook",
        ] {
            let sub = root
                .get_subcommands()
                .find(|s| s.get_name() == name || s.get_all_aliases().any(|a| a == name))
                .unwrap_or_else(|| panic!("missing subcommand {name}"));
            assert!(
                !sub.is_disable_help_flag_set(),
                "`rtk {name} --help` is RTK's own, not a wrapped tool's"
            );
        }
    }

    // ---- #4198 fuzz: a wrapper must never answer a meta flag itself ----

    /// Every subcommand path under `rtk` that forwards to a native tool, and every path
    /// that is RTK's own. Read off the built tree so a new subcommand joins the fuzz on
    /// its own.
    fn classified_paths() -> (Vec<Vec<String>>, Vec<Vec<String>>) {
        fn walk(
            cmd: &clap::Command,
            path: &[String],
            rtk_own: bool,
            wrappers: &mut Vec<Vec<String>>,
            own: &mut Vec<Vec<String>>,
        ) {
            for sub in cmd.get_subcommands() {
                if sub.get_name() == "help" {
                    continue;
                }
                let mut here = path.to_vec();
                here.push(sub.get_name().to_string());
                // Only at depth 1: `rtk test` is RTK's, `rtk dotnet test` is dotnet's.
                let mine = rtk_own
                    || (path.is_empty()
                        && core::constants::RTK_META_COMMANDS.contains(&sub.get_name()));
                if mine {
                    own.push(here.clone());
                } else if forwards_to_native_tool(sub) {
                    wrappers.push(here.clone());
                }
                walk(sub, &here, mine, wrappers, own);
            }
        }
        let mut built = rtk_command();
        built.build();
        let (mut wrappers, mut own) = (Vec::new(), Vec::new());
        walk(&built, &[], false, &mut wrappers, &mut own);
        (wrappers, own)
    }

    /// Argv shapes a caller reaches for, with `meta` dropped at every position of each.
    fn argv_shapes(meta: &str) -> Vec<Vec<String>> {
        // Decoys chosen to exercise the parser rather than the tool: a value-taking flag,
        // a short cluster, an attached value, a bare operand, and the boundary itself.
        const BASES: &[&[&str]] = &[
            &[],
            &["pattern"],
            &["-n"],
            &["-rn", "src/"],
            &["--color=always"],
            &["-e", "x"],
            &["a", "b", "c"],
            &["--", "after"],
            &["before", "--", "after"],
        ];
        let mut out = Vec::new();
        for base in BASES {
            for at in 0..=base.len() {
                let mut argv: Vec<String> = base.iter().map(|s| s.to_string()).collect();
                argv.insert(at, meta.to_string());
                out.push(argv);
            }
        }
        out
    }

    /// The #4198 invariant, over the whole surface: whatever a caller types, RTK never
    /// answers a wrapped tool's `-h`, `--help`, `-V`, `--version` or `help` with its own
    /// usage. Any other parse outcome is fine, since the args reach the tool either
    /// directly or through the raw-exec fallback.
    #[test]
    fn fuzz_no_wrapper_ever_answers_a_meta_flag_itself() {
        let (wrappers, _) = classified_paths();
        assert!(wrappers.len() > 100, "expected the full wrapper surface");
        let mut cmd = rtk_command();
        let mut checked = 0usize;
        for meta in ["-h", "--help", "-V", "--version", "help"] {
            for path in &wrappers {
                for extra in argv_shapes(meta) {
                    let argv: Vec<String> = std::iter::once("rtk".to_string())
                        .chain(path.iter().cloned())
                        .chain(extra.iter().cloned())
                        .collect();
                    checked += 1;
                    if let Err(e) = cmd.try_get_matches_from_mut(&argv) {
                        assert!(
                            !matches!(
                                e.kind(),
                                ErrorKind::DisplayHelp
                                    | ErrorKind::DisplayVersion
                                    | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
                            ),
                            "RTK answered `{}` itself",
                            argv.join(" ")
                        );
                    }
                }
            }
        }
        assert!(checked > 10_000, "fuzz did not cover enough, got {checked}");
    }

    /// The inverse, so the rule above cannot be satisfied by releasing everything: RTK's
    /// own commands still answer `-h` and `--help`.
    #[test]
    fn fuzz_rtk_own_commands_still_answer_their_own_help() {
        let (_, own) = classified_paths();
        let mut cmd = rtk_command();
        for path in &own {
            for meta in ["-h", "--help"] {
                let argv: Vec<String> = std::iter::once("rtk".to_string())
                    .chain(path.iter().cloned())
                    .chain(std::iter::once(meta.to_string()))
                    .collect();
                match cmd.try_get_matches_from_mut(&argv) {
                    Err(e) if e.kind() == ErrorKind::DisplayHelp => {}
                    other => panic!(
                        "`{}` should print RTK's own help, got {:?}",
                        argv.join(" "),
                        other.err().map(|e| e.kind())
                    ),
                }
            }
        }
    }

    /// Nothing the caller typed may be dropped on the way to the tool: when the parse
    /// succeeds, every token still appears in the leaf subcommand's own values.
    #[test]
    fn fuzz_wrapper_args_reach_the_leaf_verbatim() {
        /// Descends to the leaf, collecting the subcommand names passed on the way. Past
        /// the wrapper's own path those names are the caller's tokens: an
        /// `external_subcommand` arm stores the first one as the subcommand name.
        fn leaf<'m>(
            m: &'m clap::ArgMatches,
            depth: usize,
            names: &mut Vec<String>,
        ) -> &'m clap::ArgMatches {
            match m.subcommand() {
                Some((name, sub)) => {
                    if depth == 0 {
                        names.push(name.to_string());
                    }
                    leaf(sub, depth.saturating_sub(1), names)
                }
                None => m,
            }
        }
        let (wrappers, _) = classified_paths();
        let mut cmd = rtk_command();
        for meta in ["-h", "--help"] {
            for path in &wrappers {
                for extra in argv_shapes(meta) {
                    let argv: Vec<String> = std::iter::once("rtk".to_string())
                        .chain(path.iter().cloned())
                        .chain(extra.iter().cloned())
                        .collect();
                    let Ok(m) = cmd.try_get_matches_from_mut(&argv) else {
                        continue; // a parse error routes to the raw-exec fallback
                    };
                    let mut names = Vec::new();
                    let leaf = leaf(&m, path.len(), &mut names);
                    // An `external_subcommand` arm collects OsString, everything else String.
                    let seen: Vec<String> = leaf
                        .ids()
                        .flat_map(|id| {
                            let strs = leaf
                                .try_get_many::<String>(id.as_str())
                                .ok()
                                .flatten()
                                .map(|v| v.cloned().collect::<Vec<_>>())
                                .unwrap_or_default();
                            let os = leaf
                                .try_get_many::<std::ffi::OsString>(id.as_str())
                                .ok()
                                .flatten()
                                .map(|v| {
                                    v.map(|o| o.to_string_lossy().into_owned())
                                        .collect::<Vec<_>>()
                                })
                                .unwrap_or_default();
                            strs.into_iter().chain(os)
                        })
                        .collect();
                    assert!(
                        seen.iter().chain(names.iter()).any(|v| v == meta),
                        "`{}` parsed but `{meta}` reached nothing: {seen:?} {names:?}",
                        argv.join(" ")
                    );
                }
            }
        }
    }

    /// Commands that wrap nothing are not in `RTK_META_COMMANDS`, so the fuzz above never
    /// reaches them. Removing the `forwards_to_native_tool` early return passes everything
    /// else and breaks exactly these: `read` and `log` fall back to resolving a binary of
    /// that name, `diff` and `env` print GNU's usage.
    #[test]
    fn rtk_commands_that_wrap_nothing_keep_their_help() {
        let root = rtk_command();
        for name in ["read", "diff", "log", "env", "json", "deps", "smart"] {
            let sub = root
                .get_subcommands()
                .find(|s| s.get_name() == name || s.get_all_aliases().any(|a| a == name))
                .unwrap_or_else(|| panic!("missing subcommand {name}"));
            assert!(
                !forwards_to_native_tool(sub),
                "`rtk {name}` wraps nothing, so it must not be treated as a wrapper"
            );
            assert!(
                !sub.is_disable_help_flag_set(),
                "`rtk {name} --help` is RTK's own"
            );
        }
    }

    /// `pods` is RTK's alias for `get pods`, so `extra` carries a usage request down and
    /// nothing else: anything more would reach a `get` already pinned to `-o json`.
    #[test]
    fn k8s_alias_forwards_only_a_usage_request() {
        let owned = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let filtered = |all, extra: &[&str]| {
            build_k8s_namespace_args("pods", None, all, owned(extra)).filtered_args()
        };

        assert_eq!(filtered(true, &[]), vec!["-A"]);
        assert_eq!(
            build_k8s_namespace_args("pods", Some("kube-system".into()), false, Vec::new())
                .filtered_args(),
            vec!["-n", "kube-system"]
        );
        // The request is appended after the namespace flags RTK adds.
        assert_eq!(filtered(true, &["--help"]), vec!["-A", "--help"]);
        assert_eq!(filtered(false, &["-h"]), vec!["-h"]);

        match build_k8s_namespace_args("pods", None, false, owned(&["--", "--help"])) {
            K8sAlias::Raw(argv) => assert_eq!(
                argv.iter()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect::<Vec<_>>(),
                vec!["pods", "--", "--help"]
            ),
            K8sAlias::Filtered(args) => panic!("expected a raw run, got {args:?}"),
        }

        match build_k8s_namespace_args("pods", None, true, owned(&["-o", "wide"])) {
            K8sAlias::Raw(argv) => assert_eq!(
                argv.iter()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect::<Vec<_>>(),
                vec!["pods", "-o", "wide"]
            ),
            K8sAlias::Filtered(args) => panic!("expected a raw run, got {args:?}"),
        }
    }

    #[test]
    fn rtk_composite_commands_keep_their_help() {
        let root = rtk_command();
        for name in ["err", "test", "summary", "format"] {
            let sub = root
                .get_subcommands()
                .find(|s| s.get_name() == name || s.get_all_aliases().any(|a| a == name))
                .unwrap_or_else(|| panic!("missing subcommand {name}"));
            assert!(
                !sub.is_disable_help_flag_set(),
                "`rtk {name} --help` has no single wrapped tool to defer to"
            );
        }
    }

    #[test]
    fn rtk_help_subcommand_still_reaches_wrapper_usage() {
        let err = match try_parse_cli_from(["rtk", "help", "grep"]) {
            Err(e) => e,
            Ok(_) => panic!("`rtk help grep` renders usage via a clap error"),
        };
        assert_eq!(err.kind(), ErrorKind::DisplayHelp);
        let rendered = err.to_string();
        assert!(
            rendered.contains("--max-len"),
            "should list RTK's own grep options, got: {rendered}"
        );
    }

    #[test]
    fn test_run_command_with_explicit_shell() {
        let cli =
            Cli::try_parse_from(["rtk", "run", "--shell", "fish", "-c", "echo (pwd)"]).unwrap();
        match cli.command {
            Commands::Run {
                command,
                shell,
                args,
            } => {
                assert_eq!(command, Some("echo (pwd)".to_string()));
                assert_eq!(shell, Some("fish".to_string()));
                assert!(args.is_empty());
            }
            _ => panic!("Expected Run command"),
        }
    }

    #[test]
    fn test_run_shell_requires_command_string() {
        assert!(Cli::try_parse_from(["rtk", "run", "--shell", "fish", "echo"]).is_err());
    }

    #[test]
    fn test_hook_claude_parses() {
        let cli = try_parse_cli_from(["rtk", "hook", "claude"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Hook {
                command: HookCommands::Claude
            }
        ));
    }

    #[test]
    fn hook_commands_skip_the_telemetry_ping() {
        for args in [&["rtk", "hook", "claude"][..], &["rtk", "hook", "codex"]] {
            assert!(
                !pings_telemetry(&try_parse_cli_from(args)),
                "{args:?} must not ping"
            );
        }
    }

    #[test]
    fn telemetry_forget_skips_the_telemetry_ping() {
        assert!(
            !pings_telemetry(&try_parse_cli_from(["rtk", "telemetry", "forget"])),
            "a ping thread started by `forget` could recreate the marker it deletes"
        );
    }

    #[test]
    fn other_invocations_still_run_the_ping() {
        for args in [
            &["rtk", "ls"][..],
            &["rtk", "gain"],
            &["rtk", "telemetry", "status"],
            &["rtk", "--help"],
            &["rtk", "--version"],
            // Rejected by clap: an unknown command runs through the fallback,
            // and a hook with a bad flag never reaches the hook processor.
            &["rtk", "uname", "-s"],
            &["rtk", "hook", "claude", "--bogus"],
        ] {
            assert!(
                pings_telemetry(&try_parse_cli_from(args)),
                "{args:?} must ping"
            );
        }
    }

    #[test]
    fn test_hook_trae_parses() {
        let cli = try_parse_cli_from(["rtk", "hook", "trae"]);
        assert!(cli.is_ok());
    }

    #[test]
    fn test_hook_codex_parses() {
        let cli = try_parse_cli_from(["rtk", "hook", "codex"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Hook {
                command: HookCommands::Codex
            }
        ));
    }

    #[test]
    fn test_hook_check_parses() {
        let cli = try_parse_cli_from(["rtk", "hook", "check", "git", "status"]).unwrap();
        match cli.command {
            Commands::Hook {
                command: HookCommands::Check { agent, command },
            } => {
                assert_eq!(agent, "claude");
                assert_eq!(command, vec!["git", "status"]);
            }
            _ => panic!("Expected Hook Check command"),
        }
    }

    #[test]
    fn test_hook_check_with_agent() {
        let cli =
            try_parse_cli_from(["rtk", "hook", "check", "--agent", "gemini", "cargo", "test"])
                .unwrap();
        match cli.command {
            Commands::Hook {
                command: HookCommands::Check { agent, command },
            } => {
                assert_eq!(agent, "gemini");
                assert_eq!(command, vec!["cargo", "test"]);
            }
            _ => panic!("Expected Hook Check command"),
        }
    }

    #[test]
    fn test_hook_check_preserves_double_dash_in_command() {
        let cli = try_parse_cli_from([
            "rtk",
            "hook",
            "check",
            "shadowenv",
            "exec",
            "--",
            "git",
            "status",
        ])
        .unwrap();
        match cli.command {
            Commands::Hook {
                command: HookCommands::Check { agent, command },
            } => {
                assert_eq!(agent, "claude");
                assert_eq!(command, vec!["shadowenv", "exec", "--", "git", "status"]);
            }
            _ => panic!("Expected Hook Check command"),
        }
    }

    #[test]
    fn test_proxy_is_a_silent_alias_for_bypass() {
        use clap::CommandFactory;

        let cli = Cli::try_parse_from(["rtk", "proxy", "echo", "hi"]).expect("alias parses");
        match cli.command {
            Commands::Bypass { args } => assert_eq!(args, vec!["echo", "hi"]),
            other => panic!("`rtk proxy` must resolve to Bypass, got {other:?}"),
        }
        let direct =
            Cli::try_parse_from(["rtk", "bypass", "echo", "hi"]).expect("canonical parses");
        match direct.command {
            Commands::Bypass { args } => assert_eq!(args, vec!["echo", "hi"]),
            other => panic!("expected Bypass, got {other:?}"),
        }
        assert!(
            core::constants::RTK_META_COMMANDS.contains(&"proxy"),
            "the alias must never fall back to raw execution"
        );
        assert!(
            !Cli::command()
                .get_subcommands()
                .any(|c| c.get_name() == "proxy"),
            "the deprecated alias must stay out of the command list"
        );
    }

    #[test]
    fn test_kubectl_services_selector() {
        let cli =
            Cli::try_parse_from(["rtk", "kubectl", "services", "-l", "tier=frontend"]).unwrap();
        match cli.command {
            Commands::Kubectl {
                global,
                command: KubectlCommands::Services { selector, all, .. },
            } => {
                assert_eq!(selector.as_deref(), Some("tier=frontend"));
                assert!(global.to_args().is_empty());
                assert!(!all);
            }
            _ => panic!("Expected Kubectl Services command"),
        }
    }

    #[test]
    fn test_meta_command_list_is_complete() {
        // Verify all meta-commands are in the guard list by checking they parse with valid syntax
        let meta_cmds_that_parse = [
            vec!["rtk", "gain"],
            vec!["rtk", "discover"],
            vec!["rtk", "learn"],
            vec!["rtk", "init"],
            vec!["rtk", "config"],
            vec!["rtk", "bypass", "echo", "hi"],
            vec!["rtk", "run", "-c", "echo hi"],
            vec!["rtk", "hook-audit"],
            vec!["rtk", "cc-economics"],
        ];
        for args in &meta_cmds_that_parse {
            let result = try_parse_cli_from(args.iter());
            assert!(
                result.is_ok(),
                "Meta-command {:?} should parse successfully",
                args
            );
        }
    }

    #[test]
    fn test_shell_split_simple() {
        assert_eq!(
            shell_split("head -50 file.php"),
            vec!["head", "-50", "file.php"]
        );
    }

    #[test]
    fn test_shell_split_double_quotes() {
        assert_eq!(
            shell_split(r#"git log --format="%H %s""#),
            vec!["git", "log", "--format=%H %s"]
        );
    }

    #[test]
    fn test_shell_split_single_quotes() {
        assert_eq!(
            shell_split("grep -r 'hello world' ."),
            vec!["grep", "-r", "hello world", "."]
        );
    }

    #[test]
    fn test_shell_split_single_word() {
        assert_eq!(shell_split("ls"), vec!["ls"]);
    }

    #[test]
    fn test_shell_split_empty() {
        let result: Vec<String> = shell_split("");
        assert!(result.is_empty());
    }

    #[test]
    fn test_rewrite_clap_multi_args() {
        // `rtk rewrite ls -al` must not have Clap reject `-al` as an
        // unknown flag. With trailing_var_arg + allow_hyphen_values,
        // multiple args are accepted and joined into a single command string.
        let cases = vec![
            vec!["rtk", "rewrite", "ls", "-al"],
            vec!["rtk", "rewrite", "git", "status"],
            vec!["rtk", "rewrite", "npm", "exec"],
            vec!["rtk", "rewrite", "cargo", "test"],
            vec!["rtk", "rewrite", "du", "-sh", "."],
            vec!["rtk", "rewrite", "head", "-50", "file.txt"],
        ];
        for args in &cases {
            let result = try_parse_cli_from(args.iter());
            assert!(
                result.is_ok(),
                "rtk rewrite {:?} should parse (was failing before trailing_var_arg fix)",
                &args[2..]
            );
            if let Ok(cli) = result {
                match cli.command {
                    Commands::Rewrite { ref args } => {
                        assert!(args.len() >= 2, "rewrite args should capture all tokens");
                    }
                    _ => panic!("expected Rewrite command"),
                }
            }
        }
    }

    #[test]
    fn test_rewrite_clap_quoted_single_arg() {
        // Quoted form: `rtk rewrite "git status"` — single arg containing spaces
        let result = try_parse_cli_from(["rtk", "rewrite", "git status"]);
        assert!(result.is_ok());
        if let Ok(cli) = result {
            match cli.command {
                Commands::Rewrite { ref args } => {
                    assert_eq!(args.len(), 1);
                    assert_eq!(args[0], "git status");
                }
                _ => panic!("expected Rewrite command"),
            }
        }
    }

    #[test]
    fn test_rewrite_help_documents_each_exit_code() {
        use clap::CommandFactory;

        let help = Cli::command()
            .find_subcommand_mut("rewrite")
            .expect("rewrite subcommand should exist")
            .render_long_help()
            .to_string();

        // clap joins consecutive doc lines into one paragraph, so each code
        // needs its own paragraph to render on its own line.
        for code in 0..=3 {
            assert!(
                help.contains(&format!("\n\n{code} - ")),
                "rewrite help should give exit {code} its own paragraph:\n{help}"
            );
        }
        assert!(help.contains("RTK_REWRITE_HOST"), "{help}");
    }

    #[test]
    fn test_merge_filters_with_no_args() {
        let filters = vec![];
        let args = vec!["--depth=0".to_string(), "--no-verbose".to_string()];
        let expected_args = vec!["--depth=0", "--no-verbose"];
        assert_eq!(
            merge_pnpm_args(&filters, false, false, &args),
            expected_args
        );
    }

    #[test]
    fn test_merge_filters_with_args() {
        let filters = vec!["@app1".to_string(), "@app2".to_string()];
        let args = vec![
            "--filter=@app3".to_string(),
            "--depth=0".to_string(),
            "--no-verbose".to_string(),
        ];
        let expected_args = vec![
            "--filter=@app1",
            "--filter=@app2",
            "--filter=@app3",
            "--depth=0",
            "--no-verbose",
        ];
        assert_eq!(
            merge_pnpm_args(&filters, false, false, &args),
            expected_args
        );
    }

    #[test]
    fn test_merge_filters_with_no_args_os() {
        let filters = vec![];
        let args = vec![OsString::from("--depth=0")];
        let expected_args = vec![OsString::from("--depth=0")];
        assert_eq!(
            merge_pnpm_args_os(&filters, false, false, &args),
            expected_args
        );
    }

    #[test]
    fn test_merge_filters_with_args_os() {
        let filters = vec!["@app1".to_string()];
        let args = vec![OsString::from("--depth=0")];
        let expected_args = vec![
            OsString::from("--filter=@app1"),
            OsString::from("--depth=0"),
        ];
        assert_eq!(
            merge_pnpm_args_os(&filters, false, false, &args),
            expected_args
        );
    }

    #[test]
    fn test_merge_recursive_workspace_root_ordering() {
        // Global flags come first, then filters, then the subcommand args —
        // executed as `pnpm <sub> -r -w --filter=@app <args>` (position-independent,
        // verified empirically; see pnpm_global_flags docs).
        let filters = vec!["@app".to_string()];
        let args = vec!["--depth=0".to_string()];
        assert_eq!(
            merge_pnpm_args(&filters, true, true, &args),
            vec!["-r", "-w", "--filter=@app", "--depth=0"]
        );
        // No flags → unchanged from the filters-only behavior.
        assert_eq!(merge_pnpm_args(&[], false, false, &args), vec!["--depth=0"]);
    }

    #[test]
    fn test_validate_pnpm_globals_warns_on_typecheck() {
        let cmd = PnpmCommands::Typecheck { args: vec![] };
        assert!(validate_pnpm_globals(true, false, &cmd).is_some());
        assert!(validate_pnpm_globals(false, true, &cmd).is_some());
        // Both flags at once: single warning naming both.
        let both = validate_pnpm_globals(true, true, &cmd).unwrap();
        assert!(both.contains("-r") && both.contains("-w"));
        assert!(validate_pnpm_globals(false, false, &cmd).is_none());
        // Non-typecheck subcommands forward the flags → no warning.
        let install = PnpmCommands::Install { args: vec![] };
        assert!(validate_pnpm_globals(true, true, &install).is_none());
    }

    #[test]
    fn test_pnpm_subcommand_with_filter() {
        let cli = try_parse_cli_from([
            "rtk", "pnpm", "--filter", "@app1", "--filter", "@app2", "list", "--filter", "@app3",
            "--filter", "@app4", "--prod",
        ])
        .unwrap();
        match cli.command {
            Commands::Pnpm {
                filter,
                command: PnpmCommands::List { depth, args },
                ..
            } => {
                assert_eq!(depth, 0);
                assert_eq!(filter, vec!["@app1", "@app2"]);
                assert_eq!(
                    args,
                    vec!["--filter", "@app3", "--filter", "@app4", "--prod"]
                );
            }
            _ => panic!("Expected Pnpm List command"),
        }
    }

    #[test]
    fn test_git_push_u_flag_passes_through() {
        let cli = try_parse_cli_from(["rtk", "git", "push", "-u", "origin", "my-branch"]).unwrap();
        match cli.command {
            Commands::Git {
                command: GitCommands::Push { args },
                ..
            } => {
                assert!(
                    args.contains(&"-u".to_string()),
                    "-u must be forwarded to git push, got: {:?}",
                    args
                );
            }
            _ => panic!("Expected Git Push command"),
        }
    }

    #[test]
    fn test_pnpm_subcommand_with_short_filter() {
        // -F is the short form of --filter in pnpm
        let cli =
            try_parse_cli_from(["rtk", "pnpm", "-F", "@app1", "-F", "@app2", "list"]).unwrap();
        match cli.command {
            Commands::Pnpm { filter, .. } => {
                assert_eq!(filter, vec!["@app1", "@app2"]);
            }
            _ => panic!("Expected Pnpm command"),
        }
    }

    #[test]
    fn test_pnpm_typecheck_without_filters() {
        let cli = try_parse_cli_from([
            "rtk",
            "pnpm",
            "typecheck",
            "--filter",
            "@app3",
            "--filter",
            "@app4",
        ])
        .unwrap();
        match cli.command {
            Commands::Pnpm {
                filter, command, ..
            } => {
                let warning = validate_pnpm_filters(&filter, &command);

                assert!(filter.is_empty());
                assert!(warning.is_none())
            }
            _ => panic!("Expected Pnpm Build command"),
        }
    }

    #[test]
    fn test_pnpm_typecheck_with_filters() {
        let cli = try_parse_cli_from([
            "rtk",
            "pnpm",
            "--filter",
            "@app1",
            "--filter",
            "@app2",
            "typecheck",
            "--filter",
            "@app3",
            "--filter",
            "@app4",
        ])
        .unwrap();
        match cli.command {
            Commands::Pnpm {
                filter, command, ..
            } => {
                let warning = validate_pnpm_filters(&filter, &command).unwrap();

                assert_eq!(filter, vec!["@app1", "@app2"]);
                assert_eq!(
                    warning,
                    "[rtk] warning: --filter is not yet supported for pnpm tsc, filters preceding the subcommand will be ignored"
                )
            }
            _ => panic!("Expected Pnpm Build command"),
        }
    }

    #[test]
    #[ignore] // Integration test: requires `cargo build` first
    fn test_broken_pipe_does_not_crash() {
        // A throwaway repo, not whichever one the contributor happens to be sitting in:
        // outside a repo `git log` only errors, and the test stops exercising the pipe.
        let repo = test_isolation::temp_git_repo();

        let mut child = test_isolation::rtk_command()
            .args(["git", "log", "--oneline", "-50"])
            .current_dir(repo.path())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("Failed to spawn rtk");

        // Read one byte then drop stdout to close the pipe.
        let mut stdout = child.stdout.take().unwrap();
        let mut buf = [0u8; 1];
        let _ = std::io::Read::read(&mut stdout, &mut buf);

        let status = child.wait().expect("Failed to wait for rtk");
        let code = status.code().unwrap_or(-1);

        assert_ne!(
            code, 134,
            "rtk crashed with SIGABRT (exit 134) on broken pipe - SIGPIPE handler missing"
        );
    }

    #[test]
    fn ng_native_flags_and_separator_reach_the_filter() {
        for flags in [
            vec!["build", "--help"],
            vec!["build", "--verbose"],
            vec!["build", "--watch"],
            vec!["build", "--output-path", "dist folder"],
            vec!["build", "--", "--help"],
        ] {
            let mut argv = vec!["rtk", "ng"];
            argv.extend(flags.iter().copied());
            let cli = Cli::try_parse_from(argv).unwrap();
            match cli.command {
                Commands::Ng { args } => assert_eq!(args, flags),
                _ => panic!("expected Angular command"),
            }
        }
    }

    #[test]
    fn test_fallback_skips_supported_global_flags_before_command() {
        for flags in [
            vec!["-v"],
            vec!["--verbose"],
            vec!["-vv"],
            vec!["-v", "-v"],
            vec!["--skip-env"],
            vec!["-vvv", "--skip-env"],
        ] {
            let args: Vec<String> = flags
                .into_iter()
                .chain(["echo", "--help"])
                .map(str::to_string)
                .collect();
            assert_eq!(
                fallback_command_args(&args),
                Some(vec!["echo".to_string(), "--help".to_string()])
            );
        }
    }

    #[test]
    fn test_fallback_rejects_unrecognized_leading_flag() {
        for flag in ["-u", "-vx", "-", "--ultra-compact", "--verbose=1"] {
            let args = [flag.to_string(), "echo".to_string(), "hi".to_string()];
            assert_eq!(fallback_command_args(&args), None, "accepted {flag}");
        }
    }

    #[test]
    fn test_npx_unknown_tool_passthrough() {
        // The bug (rtk-ai/rtk#815) was that unknown tools under `rtk npx`
        // were dispatched to `npm` instead of `npx`. At the parse level, the
        // Npx variant must carry all args through unchanged so the dispatch
        // arm can forward them to npx.
        let cli = try_parse_cli_from(["rtk", "npx", "cowsay", "hello"]).unwrap();
        match cli.command {
            Commands::Npx { args } => {
                assert_eq!(args, vec!["cowsay", "hello"]);
            }
            _ => panic!("Expected Commands::Npx for unknown tool"),
        }
    }

    #[test]
    fn test_init_pi_flag_rejected() {
        // --pi has been removed; --agent pi is the canonical form
        let result = try_parse_cli_from(["rtk", "init", "--pi"]);
        assert!(result.is_err(), "--pi must be rejected as unknown argument");
    }

    #[test]
    fn test_init_agent_pi_parses() {
        let cli = try_parse_cli_from(["rtk", "init", "--agent", "pi"]).unwrap();
        match cli.command {
            Commands::Init { agent, .. } => {
                assert_eq!(
                    agent,
                    Some(AgentTarget::Pi),
                    "--agent pi must set Pi variant"
                );
            }
            _ => panic!("Expected Init command"),
        }
    }

    #[test]
    fn test_init_uninstall_agent_pi_parses() {
        let cli = try_parse_cli_from(["rtk", "init", "--uninstall", "--agent", "pi", "--global"])
            .unwrap();
        match cli.command {
            Commands::Init {
                uninstall,
                agent,
                global,
                ..
            } => {
                assert!(uninstall);
                assert_eq!(agent, Some(AgentTarget::Pi));
                assert!(global);
            }
            _ => panic!("Expected Init command"),
        }
    }

    #[test]
    fn test_kubectl_global_args_to_args_empty() {
        let global = KubectlGlobalArgs {
            context: None,
            kubeconfig: None,
            namespace: None,
            impersonate: None,
        };
        assert!(global.to_args().is_empty());
    }

    // --- grep argument routing (clap layer) ---
    //
    // The `Grep` variant funnels the pattern, path, and every native grep/rg flag
    // into one trailing slot so `src/cmds/system/search.rs` parses them with full
    // grep/rg semantics. These tests pin that routing.

    /// Parse `rtk grep …` and return the captured `extra_args`, or `None` if
    /// clap rejects the invocation (e.g. a colliding short option mis-binds).
    fn grep_extra_args(args: &[&str]) -> Option<Vec<String>> {
        match try_parse_cli_from(args).ok()?.command {
            Commands::Grep { extra_args, .. } => Some(extra_args),
            _ => None,
        }
    }

    #[test]
    fn test_grep_parse_simple_pattern_path() {
        assert_eq!(
            grep_extra_args(&["rtk", "grep", "FOO", "src/"]).unwrap(),
            vec!["FOO", "src/"]
        );
    }

    #[test]
    fn test_grep_parse_combined_short_cluster() {
        // `-rn` is a native grep cluster (recursive + line-numbers); it must
        // reach search.rs intact, not be intercepted by clap.
        assert_eq!(
            grep_extra_args(&["rtk", "grep", "-rn", "FOO", "src/"]).unwrap(),
            vec!["-rn", "FOO", "src/"]
        );
    }

    #[test]
    fn test_grep_parse_value_flag_after_context() {
        // `-A 3` (after-context) — the value must not be stolen by clap.
        assert_eq!(
            grep_extra_args(&["rtk", "grep", "-A", "3", "FOO", "file"]).unwrap(),
            vec!["-A", "3", "FOO", "file"]
        );
    }

    #[test]
    fn test_grep_parse_invert_match_v_not_shadowed() {
        // `-v` (invert-match) must reach grep, not be captured as rtk's
        // top-level verbose flag.
        assert_eq!(
            grep_extra_args(&["rtk", "grep", "-v", "FOO", "file"]).unwrap(),
            vec!["-v", "FOO", "file"]
        );
    }

    #[test]
    fn test_grep_parse_alternation_pattern_intact() {
        // Extended-regex alternation must pass through untouched.
        assert_eq!(
            grep_extra_args(&["rtk", "grep", "-nE", "a|b", "file"]).unwrap(),
            vec!["-nE", "a|b", "file"]
        );
    }

    #[test]
    fn test_grep_parse_files_with_matches_l() {
        // Native grep `-l` (files-with-matches). Must parse and pass `-l` through.
        assert_eq!(
            grep_extra_args(&["rtk", "grep", "-l", "FOO", "src/"]).unwrap(),
            vec!["-l", "FOO", "src/"]
        );
    }

    #[test]
    fn test_grep_parse_type_t_forwarded() {
        // `-t TYPE` is rg-only and must reach the engine: `rtk rg` filters by
        // type, `rtk grep` surfaces grep's own `invalid option -- 't'`.
        assert_eq!(
            grep_extra_args(&["rtk", "grep", "-t", "rust", "FOO", "src/"]).unwrap(),
            vec!["-t", "rust", "FOO", "src/"]
        );
    }

    #[test]
    fn test_grep_file_type_option_is_gone() {
        // `--file-type` was removed, not merely un-shorted: an unknown long flag
        // routes to extra_args and is the engine's problem. Re-adding the option
        // would bind it here and cost extra_args these two tokens.
        assert_eq!(
            grep_extra_args(&["rtk", "grep", "--file-type", "rust", "FOO", "src/"]).unwrap(),
            vec!["--file-type", "rust", "FOO", "src/"]
        );
    }

    /// Parse `rtk grep …` into the full `Grep` field set for inspection.
    fn parse_grep(args: &[&str]) -> Result<(usize, usize, bool, Vec<String>), clap::Error> {
        match try_parse_cli_from(args)?.command {
            Commands::Grep {
                max_len,
                max,
                context_only,
                extra_args,
            } => Ok((max_len, max, context_only, extra_args)),
            _ => unreachable!("parsed a grep command"),
        }
    }

    #[test]
    fn test_grep_long_options_bind_before_pattern() {
        // Long-only knobs must still bind when placed before the pattern, with
        // only the pattern/path landing in extra_args.
        let (max_len, max, context_only, extra_args) = parse_grep(&[
            "rtk",
            "grep",
            "--max-len",
            "40",
            "--max",
            "5",
            "--context-only",
            "FOO",
            "path",
        ])
        .unwrap();
        assert_eq!(max_len, 40);
        assert_eq!(max, 5);
        assert!(context_only);
        assert_eq!(extra_args, vec!["FOO", "path"]);
    }

    #[test]
    fn test_grep_options_after_pattern_stay_in_extra_args() {
        // Once the pattern starts the trailing slot, later tokens — even rtk's
        // own `--max-len` — pass through verbatim rather than binding as options.
        // The mechanism is `allow_hyphen_values`, not `trailing_var_arg`.
        let (max_len, _, _, extra_args) =
            parse_grep(&["rtk", "grep", "FOO", "--max-len", "40"]).unwrap();
        assert_eq!(
            max_len, 80,
            "option after pattern must NOT bind (default kept)"
        );
        assert_eq!(extra_args, vec!["FOO", "--max-len", "40"]);
    }

    #[test]
    fn test_grep_version_routes_to_extra_args() {
        // `--version` is not a subcommand flag (version isn't propagated), so it
        // lands in extra_args, and search::run's --version/--help check execs it
        // against the engine unfiltered.
        assert_eq!(
            grep_extra_args(&["rtk", "grep", "--version"]).unwrap(),
            vec!["--version"]
        );
    }

    #[test]
    fn test_grep_double_dash_consumed_by_clap() {
        // clap strips the `--` separator before populating trailing_var_arg.
        // core::args_utils::restore_double_dash re-inserts it at runtime — this
        // test pins the premise that helper depends on.
        let (_, _, _, extra_args) = parse_grep(&["rtk", "grep", "--", "-v", "file"]).unwrap();
        assert_eq!(extra_args, vec!["-v", "file"], "clap must consume the --");
    }

    #[test]
    fn test_bun_build_parses_to_arg_vector() {
        let cli = try_parse_cli_from(["rtk", "bun", "build", "--outdir", "dist"]).unwrap();
        match cli.command {
            Commands::Bun {
                command: BunCommands::Build { args },
            } => assert_eq!(args, vec!["--outdir", "dist"]),
            _ => panic!("Expected Bun Build command"),
        }
    }

    #[test]
    fn test_bun_x_parses_to_arg_vector() {
        let cli = try_parse_cli_from(["rtk", "bun", "x", "tsc", "--noEmit"]).unwrap();
        match cli.command {
            Commands::Bun {
                command: BunCommands::X { args },
            } => assert_eq!(args, vec!["tsc", "--noEmit"]),
            _ => panic!("Expected Bun X command"),
        }
    }

    #[test]
    fn test_bun_pm_ls_parses_to_typed_ls() {
        let cli = try_parse_cli_from(["rtk", "bun", "pm", "ls"]).unwrap();
        match cli.command {
            Commands::Bun {
                command:
                    BunCommands::Pm {
                        command: BunPmCommands::Ls { args },
                    },
            } => assert!(args.is_empty()),
            _ => panic!("Expected Bun Pm Ls command"),
        }
    }

    #[test]
    fn test_bun_pm_other_passes_through() {
        let cli = try_parse_cli_from(["rtk", "bun", "pm", "cache", "rm"]).unwrap();
        match cli.command {
            Commands::Bun {
                command:
                    BunCommands::Pm {
                        command: BunPmCommands::Other(args),
                    },
            } => assert_eq!(args, vec![OsString::from("cache"), OsString::from("rm")]),
            _ => panic!("Expected Bun Pm Other passthrough"),
        }
    }

    #[test]
    fn test_deno_compile_parses_to_arg_vector() {
        let cli = try_parse_cli_from(["rtk", "deno", "compile", "main.ts"]).unwrap();
        match cli.command {
            Commands::Deno {
                command: DenoCommands::Compile { args },
            } => assert_eq!(args, vec!["main.ts"]),
            _ => panic!("Expected Deno Compile command"),
        }
    }
}
