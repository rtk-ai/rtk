#!/usr/bin/env bash
# Builds and signs the update feed that `rtk auto-update` reads, then (with
# --upload) attaches it to the latest GitHub release. The "Sign update feed"
# workflow runs it after each stable release and from its Run workflow button;
# run it yourself only to try a key or to sign without GitHub Actions.
#
#   scripts/sign-update.sh -s rtk-update.key (-p rtk-update.pub | -P "<public keys>") [--built vX.Y.Z=checksums.txt] [--upload] [vX.Y.Z ...]
#
# Without versions it lists the three newest stable releases, so a client can
# still pick the previous one while the newest waits out --min-age-days.
# The hashes it signs never come from the release page, which anyone who can
# edit a release can change. A release is listed with the hashes the last
# signed feed already holds for it, or with those of --built: the checksums
# its build produced, which the release workflow passes for the release it
# just built. A release with neither is left out. Every listed archive is
# then downloaded, and nothing is signed if the release page holds another file.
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
BUILT=()
ARCHIVES='^[0-9a-f]{64}[[:space:]]+\*?(rtk|rtk-oss|rtk-proxy)-(aarch64|x86_64)-(apple-darwin|unknown-linux-musl)\.tar\.gz$'

usage() {
    sed -n '2,19p' "$0" | sed 's/^# \{0,1\}//'
    exit "${1:-0}"
}

while [ $# -gt 0 ]; do
    case "$1" in
        -s) SECRET_KEY="$2"; shift 2 ;;
        -p) PUBLIC_KEY="$2"; shift 2 ;;
        -P) PUBLIC_KEYS="$2"; shift 2 ;;
        --built) BUILT+=("$2"); shift 2 ;;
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
for entry in ${BUILT[@]+"${BUILT[@]}"}; do
    case "$entry" in
        *=*) [ -f "${entry#*=}" ] || { echo "--built $entry: no such file" >&2; exit 1; } ;;
        *) echo "--built takes vX.Y.Z=<checksums file>" >&2; exit 1 ;;
    esac
done

built_checksums() {
    local entry
    for entry in ${BUILT[@]+"${BUILT[@]}"}; do
        case "v${entry#v}" in "$1="*) printf '%s' "${entry#*=}"; return ;; esac
    done
}

verifies() {
    local key
    if [ -n "$PUBLIC_KEY" ]; then
        minisign -V -p "$PUBLIC_KEY" -m "$1" >/dev/null 2>&1 && return 0
    else
        for key in $(printf '%s' "$PUBLIC_KEYS" | tr ',' ' '); do
            minisign -V -P "$key" -m "$1" >/dev/null 2>&1 && return 0
        done
    fi
    return 1
}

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

SIGNED="$WORK/signed/update.json"
signed_on=""
mkdir -p "$WORK/signed"
while IFS= read -r tag; do
    rm -f -- "$SIGNED" "$SIGNED.minisig"
    gh release download "$tag" --repo "$REPO" --pattern update.json --pattern update.json.minisig \
        --dir "$WORK/signed" >/dev/null 2>&1 </dev/null || continue
    [ -f "$SIGNED" ] && [ -f "$SIGNED.minisig" ] || continue
    if verifies "$SIGNED"; then
        signed_on="$tag"
        break
    fi
    echo "$tag: its update.json is not signed by a key given here; ignored" >&2
done < <(
    gh release list --repo "$REPO" --exclude-drafts --exclude-pre-releases --limit 10 \
        --json tagName --jq '.[].tagName'
)
if [ -n "$signed_on" ]; then
    echo "last signed feed: $signed_on"
else
    echo "no signed feed on the 10 newest stable releases"
fi

for tag in "${VERSIONS[@]}"; do
    case "$tag" in v*) ;; *) tag="v$tag" ;; esac
    dir="$WORK/$tag"
    mkdir -p "$dir"
    assets="$dir/assets.tsv"
    built="$(built_checksums "$tag")"
    signed=""
    if [ -n "$signed_on" ]; then
        signed="$(jq -c --arg version "${tag#v}" 'first(.releases[] | select(.version == $version)) // empty' "$SIGNED")"
    fi
    if [ -n "$signed" ]; then
        origin="the last signed feed"
        printf '%s\n' "$signed" | jq -r '.assets | to_entries[] | "\(.key)\t\(.value)"' > "$assets"
        if [ -n "$built" ]; then
            while IFS=$'\t' read -r name expected; do
                awk -v name="$name" -v hash="$expected" \
                    '{ file = $2; sub(/^\*/, "", file); if (file == name && $1 == hash) same = 1 } END { exit !same }' "$built" || {
                    echo "$tag/$name: the build given with --built is not the one already signed ($expected); nothing is signed" >&2
                    exit 1
                }
            done < "$assets"
        fi
    elif [ -n "$built" ]; then
        origin="its build"
        grep -E "$ARCHIVES" "$built" | awk '{sub(/^\*/, "", $2); print $2 "\t" $1}' > "$assets" || true
        published_at="$(gh release view "$tag" --repo "$REPO" --json publishedAt --jq '.publishedAt | fromdateiso8601')"
    else
        echo "$tag: left out, it was never signed and --built gives no checksums for it" >&2
        continue
    fi
    [ -s "$assets" ] || { echo "$tag: $origin lists no macOS or Linux archive" >&2; exit 1; }
    while IFS=$'\t' read -r name expected; do
        gh release download "$tag" --repo "$REPO" --pattern "$name" --dir "$dir" </dev/null || {
            echo "$tag/$name: not on the release page, but $origin lists it; nothing is signed" >&2
            exit 1
        }
        [ -f "$dir/$name" ] || { echo "$tag/$name: not on the release page, but $origin lists it; nothing is signed" >&2; exit 1; }
        actual="$(sha256_of "$dir/$name")"
        [ "$actual" = "$expected" ] || {
            echo "$tag/$name: the release page holds $actual, but $origin says $expected. The release was changed after it was built; nothing is signed." >&2
            exit 1
        }
        rm -f -- "$dir/$name"
    done < "$assets"
    if [ -n "$signed" ]; then
        printf '%s\n' "$signed" >> "$RELEASES"
    else
        jq -Rn --arg version "${tag#v}" --argjson published_at "$published_at" '
            { version: $version, published_at: $published_at,
              assets: ([inputs | split("\t") | {(.[0]): .[1]}] | add) }' < "$assets" >> "$RELEASES"
    fi
    echo "$tag: $(wc -l < "$assets" | tr -d ' ') archives match $origin"
done
[ -s "$RELEASES" ] || { echo "no release to list: none was built by this run or signed before" >&2; exit 1; }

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

verifies "$FEED" || {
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
