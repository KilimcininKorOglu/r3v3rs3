#!/usr/bin/env bash
# Waits until a release holds every named asset in the "uploaded" state, so the checksums that
# the sign job writes cover them.
#
# The macOS archives are built on a Mac with `make release-macos` and uploaded to the draft while
# the release run builds the Linux and Windows archives. A half-finished upload is listed with
# another state, so only "uploaded" counts.
#
# Usage: wait-for-assets.sh <tag> <timeout in seconds> <asset>...
# Exits 1 and names the missing assets when the timeout passes first.
set -euo pipefail

if [ "$#" -lt 3 ]; then
    echo "usage: $0 <tag> <timeout in seconds> <asset>..." >&2
    exit 2
fi
tag=$1
timeout=$2
shift 2
interval=${WAIT_INTERVAL:-30}
deadline=$(($(date +%s) + timeout))

missing_assets() {
    local uploaded
    uploaded=$(gh release view "$tag" --json assets \
        --jq '.assets[] | select(.state == "uploaded") | .name')
    for asset in "$@"; do
        if ! printf '%s\n' "$uploaded" | grep -qxF -- "$asset"; then
            printf '%s\n' "$asset"
        fi
    done
}

while :; do
    missing=$(missing_assets "$@")
    if [ -z "$missing" ]; then
        echo "all assets are uploaded to $tag"
        exit 0
    fi
    if [ "$(date +%s)" -ge "$deadline" ]; then
        echo "these assets are not uploaded to $tag after ${timeout}s:" >&2
        printf '  %s\n' "${missing//$'\n'/$'\n'  }" >&2
        echo "build and upload them on a Mac with: make release-macos TAG=$tag" >&2
        exit 1
    fi
    echo "waiting for: $(tr '\n' ' ' <<<"$missing")"
    sleep "$interval"
done
