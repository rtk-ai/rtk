#!/usr/bin/env bash
# Test suite for the Cursor rtk-rewrite hook.
# Feeds mock preToolUse JSON through the hook with controlled PATH values.
#
# Usage: bash hooks/cursor/test-rtk-rewrite.sh

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
HOOK="${HOOK:-$SCRIPT_DIR/rtk-rewrite.sh}"
BASH_BIN=$(command -v bash)
PASS=0
FAIL=0
TOTAL=0

# Colors
GREEN='\033[32m'
RED='\033[31m'
DIM='\033[2m'
RESET='\033[0m'

TEST_TMPDIR=$(mktemp -d)
TEST_STDOUT="$TEST_TMPDIR/stdout"
TEST_STDERR="$TEST_TMPDIR/stderr"
EXPECTED_EMPTY_OBJECT="$TEST_TMPDIR/expected-empty-object"
printf '%s\n' '{}' >"$EXPECTED_EMPTY_OBJECT"
trap 'rm -rf "$TEST_TMPDIR"' EXIT

pass() {
  local description="$1"
  printf "  ${GREEN}PASS${RESET} %s\n" "$description"
  PASS=$((PASS + 1))
}

fail() {
  local description="$1"
  printf "  ${RED}FAIL${RESET} %s\n" "$description"
  FAIL=$((FAIL + 1))
}

link_tool() {
  local dir="$1"
  local tool="$2"
  local source
  source=$(command -v "$tool") || {
    echo "required test tool not found: $tool" >&2
    exit 1
  }
  ln -s "$source" "$dir/$tool"
}

write_rtk_stub() {
  local path="$1"
  local version="$2"

  cat >"$path" <<EOF
#!/bin/sh
if [ "\$1" = "--version" ]; then
  echo "rtk $version"
  exit 0
fi
if [ "\$1" = "rewrite" ] && [ "\$3" = "git status" ]; then
  echo "rtk git status"
  exit 0
fi
exit 1
EOF
  chmod +x "$path"
}

make_hook_path() {
  local dir="$1"
  local include_jq="$2"
  local rtk_version="${3:-}"

  mkdir -p "$dir"
  for tool in cat cut env grep head; do
    link_tool "$dir" "$tool"
  done
  if [ "$include_jq" = "yes" ]; then
    link_tool "$dir" jq
  fi
  if [ -n "$rtk_version" ]; then
    write_rtk_stub "$dir/rtk" "$rtk_version"
  fi
}

run_hook() {
  local test_path="$1"
  local input="$2"

  printf '%s\n' "$input" | env PATH="$test_path" "$BASH_BIN" "$HOOK" >"$TEST_STDOUT" 2>"$TEST_STDERR"
  LAST_RC=$?
  LAST_STDOUT=$(cat "$TEST_STDOUT")
  LAST_STDERR=$(cat "$TEST_STDERR")
}

assert_json_early_exit() {
  local description="$1"
  local test_path="$2"
  local expected_warning="$3"
  TOTAL=$((TOTAL + 1))

  run_hook "$test_path" '{"tool_input":{"command":"git status"}}'

  if [ "$LAST_RC" -eq 0 ] && cmp -s "$EXPECTED_EMPTY_OBJECT" "$TEST_STDOUT" && printf '%s' "$LAST_STDERR" | grep -qF "$expected_warning"; then
    printf "  ${GREEN}PASS${RESET} %s ${DIM}→ {}${RESET}\n" "$description"
    PASS=$((PASS + 1))
  else
    printf "  ${RED}FAIL${RESET} %s\n" "$description"
    printf "       expected rc: 0, stdout: {}, stderr containing: %s\n" "$expected_warning"
    printf "       actual rc:   %s, stdout: %s, stderr: %s\n" "$LAST_RC" "${LAST_STDOUT:-<empty>}" "${LAST_STDERR:-<empty>}"
    FAIL=$((FAIL + 1))
  fi
}

assert_empty_object() {
  local description="$1"
  local input="$2"
  TOTAL=$((TOTAL + 1))

  run_hook "$VALID_PATH" "$input"

  if [ "$LAST_RC" -eq 0 ] && cmp -s "$EXPECTED_EMPTY_OBJECT" "$TEST_STDOUT"; then
    printf "  ${GREEN}PASS${RESET} %s ${DIM}→ {}${RESET}\n" "$description"
    PASS=$((PASS + 1))
  else
    printf "  ${RED}FAIL${RESET} %s\n" "$description"
    printf "       expected rc: 0, stdout: {}\n"
    printf "       actual rc:   %s, stdout: %s\n" "$LAST_RC" "${LAST_STDOUT:-<empty>}"
    FAIL=$((FAIL + 1))
  fi
}

assert_rewrite() {
  local description="$1"
  local input="$2"
  TOTAL=$((TOTAL + 1))

  run_hook "$VALID_PATH" "$input"

  local continue_value permission updated_cmd
  continue_value=$(printf '%s' "$LAST_STDOUT" | jq -r '.["continue"] // empty' 2>/dev/null)
  permission=$(printf '%s' "$LAST_STDOUT" | jq -r '.permission // empty' 2>/dev/null)
  updated_cmd=$(printf '%s' "$LAST_STDOUT" | jq -r '.updated_input.command // empty' 2>/dev/null)

  if [ "$LAST_RC" -eq 0 ] && [ "$continue_value" = "true" ] && [ "$permission" = "allow" ] && [ "$updated_cmd" = "rtk git status" ]; then
    printf "  ${GREEN}PASS${RESET} %s ${DIM}→ %s${RESET}\n" "$description" "$updated_cmd"
    PASS=$((PASS + 1))
  else
    printf "  ${RED}FAIL${RESET} %s\n" "$description"
    printf "       expected rewritten command: rtk git status\n"
    printf "       actual rc: %s, stdout: %s\n" "$LAST_RC" "${LAST_STDOUT:-<empty>}"
    FAIL=$((FAIL + 1))
  fi
}

echo "============================================"
echo "  RTK Cursor Rewrite Hook Test Suite"
echo "============================================"
echo ""

MISSING_JQ_PATH="$TEST_TMPDIR/missing-jq"
MISSING_RTK_PATH="$TEST_TMPDIR/missing-rtk"
OLD_RTK_PATH="$TEST_TMPDIR/old-rtk"
VALID_PATH="$TEST_TMPDIR/valid"

make_hook_path "$MISSING_JQ_PATH" no
make_hook_path "$MISSING_RTK_PATH" yes
make_hook_path "$OLD_RTK_PATH" yes 0.24.0
make_hook_path "$VALID_PATH" yes 0.25.0

echo "--- Dependency and version exits ---"
assert_json_early_exit "jq missing returns empty JSON" \
  "$MISSING_JQ_PATH" \
  "[rtk] WARNING: jq is not installed"

assert_json_early_exit "rtk missing returns empty JSON" \
  "$MISSING_RTK_PATH" \
  "[rtk] WARNING: rtk is not installed"

assert_json_early_exit "old rtk returns empty JSON" \
  "$OLD_RTK_PATH" \
  "[rtk] WARNING: rtk 0.24.0 is too old"

echo ""
echo "--- Cursor JSON output paths ---"
assert_empty_object "empty command returns empty JSON" \
  '{"tool_input":{}}'

assert_empty_object "unrewritten command returns empty JSON" \
  '{"tool_input":{"command":"echo hello"}}'

assert_rewrite "supported command returns rewrite JSON" \
  '{"tool_input":{"command":"git status"}}'

echo ""
echo "============================================"
if [ "$FAIL" -eq 0 ]; then
  printf "  ${GREEN}ALL %s TESTS PASSED${RESET}\n" "$TOTAL"
else
  printf "  ${RED}%s FAILED${RESET} / %s total (%s passed)\n" "$FAIL" "$TOTAL" "$PASS"
fi
echo "============================================"

exit "$FAIL"
