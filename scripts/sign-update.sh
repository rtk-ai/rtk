#!/usr/bin/env bash
# Builds and signs the update feed that `rtk auto-update` reads, then (with
# --upload) attaches it to the latest GitHub release. The "Sign update feed"
# workflow runs it after each stable release and from its Run workflow button;
# run it yourself only to try a key or to sign without GitHub Actions.
#
#   scripts/sign-update.sh -s rtk-update.key (-p rtk-update.pub | -P "<public keys>") [--upload] [vX.Y.Z ...]
#
# Without versions it lists the three newest stable releases, so a client can
# still pick the previous one while the newest waits out --min-age-days.
# Every listed asset is downloaded and checked against the release's
# checksums.txt before its hash goes into the signed feed.
# -P takes the keys rtk is built with (RTK_UPDATE_PUBLIC_KEYS): the signature
# must match one of them. RTK_UPDATE_KEY_PASSWORD, when set, is given to
# minisign as the password of the secret key.

set -euo pipefail

REPO="rtk-ai/rtk"
SECRET_KEY=""
PUBLIC_KEY=""
PUBLIC_KEYS=""
MIN_AGE_DAYS=7
UPLOAD=0
VERSIONS=()

usage() {
    sed -n '2,15p' "$0" | sed 's/^# \{0,1\}//'
    exit "${1:-0}"
}

while [ $# -gt 0 ]; do
    case "$1" in
        -s) SECRET_KEY="$2"; shift 2 ;;
        -p) PUBLIC_KEY="$2"; shift 2 ;;
        -P) PUBLIC_KEYS="$2"; shift 2 ;;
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
if [ -n "$PUBLIC_KEY" ]; then
    [ -f "$PUBLIC_KEY" ] || { echo "-p $PUBLIC_KEY: no such file" >&2; exit 1; }
elif [ -z "$PUBLIC_KEYS" ]; then
    echo "-p <minisign public key file> or -P \"<public keys>\" is required" >&2
    exit 1
fi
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

COMMENT="rtk update feed $(jq -r .serial "$FEED")"
if [ -n "${RTK_UPDATE_KEY_PASSWORD:-}" ]; then
    printf '%s\n' "$RTK_UPDATE_KEY_PASSWORD" | minisign -S -s "$SECRET_KEY" -m "$FEED" -x "$FEED.minisig" -t "$COMMENT"
else
    minisign -S -s "$SECRET_KEY" -m "$FEED" -x "$FEED.minisig" -t "$COMMENT"
fi

algorithm="$(sed -n 2p "$FEED.minisig" | base64 --decode | head -c 2)"
[ "$algorithm" = "ED" ] || {
    echo "rtk refuses this signature: it needs an Ed25519 key (minisign 2 makes one with -G -E) and minisign 0.11 or newer" >&2
    exit 1
}

verified=0
if [ -n "$PUBLIC_KEY" ]; then
    minisign -V -p "$PUBLIC_KEY" -m "$FEED" && verified=1
else
    for key in $(printf '%s' "$PUBLIC_KEYS" | tr ',' ' '); do
        if minisign -V -P "$key" -m "$FEED" >/dev/null 2>&1; then
            verified=1
            break
        fi
    done
fi
[ "$verified" -eq 1 ] || {
    echo "the signature matches none of the public keys given: no rtk would accept this feed" >&2
    exit 1
}

cp "$FEED" "$FEED.minisig" .
echo "Wrote update.json and update.json.minisig"

if [ "$UPLOAD" -eq 1 ]; then
    latest="$(gh release view --repo "$REPO" --json tagName --jq .tagName)"
    gh release upload "$latest" --repo "$REPO" --clobber update.json update.json.minisig
    echo "Uploaded to $latest"
else
    echo "Review the files, then run again with --upload to attach them to the latest release."
fi
