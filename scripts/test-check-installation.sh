#!/usr/bin/env bash
# Exercise the installation checker with an isolated rtk on PATH.
set -eu

script_dir=$(cd "$(dirname "$0")" && pwd)
checker=${1:-"$script_dir/check-installation.sh"}
checker=$(cd "$(dirname "$checker")" && pwd)/$(basename "$checker")
scratch=$(mktemp -d)
trap 'rm -f -- "$scratch/rtk" "$scratch/help.calls"; rmdir -- "$scratch"' EXIT

cat > "$scratch/rtk" <<'RTK'
#!/usr/bin/env bash
set -eu
case "$1" in
    --version) printf 'rtk 1.3.0\n' ;;
    gain) exit 0 ;;
    --help)
        printf 'help\n' >> "$RTK_TEST_HELP_LOG"
        printf 'Usage: rtk <COMMAND>\n\nCommands:\n'
        for command in gain git gh pnpm vitest lint tsc next prettier playwright prisma discover; do
            if [[ $RTK_TEST_MODE == missing && $command == gh ]]; then
                continue
            fi
            printf '  %-12s Description\n' "$command"
        done
        case "$RTK_TEST_MODE" in
            full|failed) printf '  pipeline    Inspect the engine\n' ;;
            full_bare) printf '  pipeline\n' ;;
            *) printf '  pipelines   Lists examples for the\n              pipeline command\n' ;;
        esac
        printf '\nOptions:\n  -h, --help   Print help for the pipeline examples\n'
        if [[ $RTK_TEST_MODE == failed ]]; then
            exit 1
        fi
        ;;
    *) exit 64 ;;
esac
RTK
chmod +x "$scratch/rtk"

check() {
    local mode=$1 output actual expected
    shift
    : > "$scratch/help.calls"
    if ! output=$(cd "$scratch" && HOME="$scratch" PATH="$scratch:$PATH" \
        RTK_TEST_HELP_LOG="$scratch/help.calls" RTK_TEST_MODE="$mode" bash "$checker" 2>&1); then
        printf 'FAIL (%s): checker exited nonzero\n%s\n' "$mode" "$output" >&2
        return 1
    fi
    actual=$(printf '%s\n' "$output" | sed -En \
        's/.*(Pipeline command (available|unavailable)|Could not read rtk --help|All checked RTK commands are available|Some checked RTK commands are missing|GitHub CLI \(missing\)|- GitHub CLI).*/\1/p' |
        sort)
    expected=$(printf '%s\n' "$@" | sort)
    if [[ $actual != "$expected" || $output == *"Full-featured RTK installation detected"* ]]; then
        printf 'FAIL (%s): expected\n%s\nChecker output\n%s\n' "$mode" "$expected" "$output" >&2
        return 1
    fi
    if [[ $(cat "$scratch/help.calls") != help ]]; then
        printf 'FAIL (%s): expected one top-level help call\n' "$mode" >&2
        return 1
    fi
    printf 'PASS (%s)\n' "$mode"
}

check full "Pipeline command available" "All checked RTK commands are available"
check full_bare "Pipeline command available" "All checked RTK commands are available"
check oss "Pipeline command unavailable" "All checked RTK commands are available"
check missing "Pipeline command unavailable" "Some checked RTK commands are missing" \
    "GitHub CLI (missing)" "- GitHub CLI"
check failed "Could not read rtk --help"
