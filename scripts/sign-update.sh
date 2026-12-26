#!/usr/bin/env bash
# Builds and signs the update feed that `rtk auto-update` reads, then (with
# --upload) attaches it to the latest GitHub release. Run it on the machine
# that holds the offline minisign key, never in CI.
#
#   scripts/sign-update.sh -s ~/.minisign/rtk-update.key -p rtk-update.pub [--upload] [vX.Y.Z ...]
#
# Without versions it lists the three newest stable releases, so a client can
# still pick the previous one while the newest waits out --min-age-days.
# Every listed asset is downloaded and checked against the release's
# checksums.txt before its hash goes into the signed feed.

set -euo pipefail

REPO="rtk-ai/rtk"
SECRET_KEY=""
PUBLIC_KEY=""
MIN_AGE_DAYS=7
UPLOAD=0
VERSIONS=()

usage() {
    sed -n '2,11p' "$0" | sed 's/^# \{0,1\}//'
    exit "${1:-0}"
}

while [ $# -gt 0 ]; do
    case "$1" in
        -s) SECRET_KEY="$2"; shift 2 ;;
        -p) PUBLIC_KEY="$2"; shift 2 ;;
        --min-age-days) MIN_AGE_DAYS="$2"; shift 2 ;;
        --upload) UPLOAD=1; shift ;;
        -h|--help) usage 0 ;;
        -*) echo "unknown option: $1" >&2; usage 1 ;;
        *) VERSIONS+=("$1"); shift ;;
    esac
done

for tool in gh jq minisign; do
    command -v "$tool" >/dev/null 2>&1 || { echo "missing tool: $tool" >&2; exit 1; }
done
[ -n "$SECRET_KEY" ] && [ -f "$SECRET_KEY" ] || { echo "-s <minisign secret key> is required" >&2; exit 1; }
[ -n "$PUBLIC_KEY" ] && [ -f "$PUBLIC_KEY" ] || { echo "-p <minisign public key> is required" >&2; exit 1; }
case "$MIN_AGE_DAYS" in ''|*[!0-9]*) echo "--min-age-days takes a whole number" >&2; exit 1 ;; esac

if command -v sha256sum >/dev/null 2>&1; then
    sha256_of() { sha256sum "$1" | awk '{print $1}'; }
else
    sha256_of() { shasum -a 256 "$1" | awk '{print $1}'; }
fi

if [ ${#VERSIONS[@]} -eq 0 ]; then
    while IFS= read -r tag; do VERSIONS+=("$tag"); done < <(
        gh release list --repo "$REPO" --exclude-drafts --exclude-pre-releases --limit 3 \
            --json tagName --jq '.[].tagName'
    )
fi
[ ${#VERSIONS[@]} -gt 0 ] || { echo "no release to list" >&2; exit 1; }

WORK="$(mktemp -d)"
trap 'rm -rf -- "$WORK"' EXIT
RELEASES="$WORK/releases.jsonl"
: > "$RELEASES"

for tag in "${VERSIONS[@]}"; do
    case "$tag" in v*) ;; *) tag="v$tag" ;; esac
    dir="$WORK/$tag"
    mkdir -p "$dir"
    published_at="$(gh release view "$tag" --repo "$REPO" --json publishedAt --jq '.publishedAt | fromdateiso8601')"
    gh release download "$tag" --repo "$REPO" --pattern checksums.txt --dir "$dir"
    assets="$dir/assets.tsv"
    grep -E '^[0-9a-f]{64}[[:space:]]+\*?(rtk|rtk-oss|rtk-proxy)-(aarch64|x86_64)-(apple-darwin|unknown-linux-musl)\.tar\.gz$' \
        "$dir/checksums.txt" | awk '{sub(/^\*/, "", $2); print $2 "\t" $1}' > "$assets"
    [ -s "$assets" ] || { echo "$tag: checksums.txt lists no macOS or Linux archive" >&2; exit 1; }
    while IFS=$'\t' read -r name expected; do
        gh release download "$tag" --repo "$REPO" --pattern "$name" --dir "$dir"
        actual="$(sha256_of "$dir/$name")"
        [ "$actual" = "$expected" ] || { echo "$tag/$name: checksum mismatch ($actual != $expected)" >&2; exit 1; }
        rm -f -- "$dir/$name"
    done < "$assets"
    jq -Rn --arg version "${tag#v}" --argjson published_at "$published_at" '
        { version: $version, published_at: $published_at,
          assets: ([inputs | split("\t") | {(.[0]): .[1]}] | add) }' < "$assets" >> "$RELEASES"
    echo "$tag: $(wc -l < "$assets" | tr -d ' ') archives checked"
done

FEED="$WORK/update.json"
jq -s --argjson serial "$(date +%s)" --argjson min_age_days "$MIN_AGE_DAYS" \
    '{schema: 1, serial: $serial, min_age_days: $min_age_days, releases: .}' "$RELEASES" > "$FEED"

minisign -S -s "$SECRET_KEY" -m "$FEED" -t "rtk update feed $(jq -r .serial "$FEED")"
minisign -V -p "$PUBLIC_KEY" -m "$FEED"

cp "$FEED" "$FEED.minisig" .
echo "Wrote update.json and update.json.minisig"

if [ "$UPLOAD" -eq 1 ]; then
    latest="$(gh release view --repo "$REPO" --json tagName --jq .tagName)"
    gh release upload "$latest" --repo "$REPO" --clobber update.json update.json.minisig
    echo "Uploaded to $latest"
else
    echo "Review the files, then run again with --upload to attach them to the latest release."
fi
