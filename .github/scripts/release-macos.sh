#!/usr/bin/env bash
# Builds the two macOS archives of the command line client on this Mac and uploads them to the
# draft release of a tag. release.yml builds every other archive; its sign job waits for these
# two (.github/scripts/wait-for-assets.sh) and then signs the checksums of all assets.
#
# Usage: release-macos.sh [build|upload|all]   (default: all)
#   TAG     the release tag, by default the tag on HEAD
#
# `build` needs HEAD on the tag and a clean work tree, so the archives hold the tagged code.
# `upload` waits for the draft that the release run creates and uploads only to a draft, never
# to a published release.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

# The minimum macOS versions of the archives that the macOS runners built before: 10.12 for
# Intel (LC_VERSION_MIN_MACOSX) and 11.0, the first release for Apple Silicon.
TARGETS="x86_64-apple-darwin:10.12 aarch64-apple-darwin:11.0"
OUT=target/release-macos
# `make licenses` writes it into target/.
LICENSES=THIRD_PARTY_LICENSES.txt
DRAFT_TIMEOUT=${DRAFT_TIMEOUT:-1200}
# Compiles through cargo-gc when it is installed, like the targets of the Makefile.
COMPILE=(cargo)
if command -v cargo-gc >/dev/null 2>&1; then COMPILE=(cargo gc); fi

fail() {
    echo "release-macos: $*" >&2
    exit 1
}

resolve_tag() {
    if [ -n "${TAG:-}" ]; then
        echo "$TAG"
        return
    fi
    git describe --exact-match --tags HEAD 2>/dev/null || fail "HEAD has no tag; set TAG=vX.Y.Z"
}

check_tree() {
    local tag=$1
    [ "$(uname -s)" = Darwin ] || fail "the archives build only on macOS"
    git rev-parse -q --verify "refs/tags/$tag" >/dev/null || fail "tag $tag does not exist"
    [ "$(git rev-parse HEAD)" = "$(git rev-parse "$tag^{commit}")" ] || fail "HEAD is not on $tag"
    [ -z "$(git status --porcelain)" ] || fail "the work tree has changes"
}

# Every linked library must come with macOS itself, or the binary does not start on another Mac.
check_binary() {
    local bin=$1 minos=$2 libs
    libs=$(otool -L "$bin" | tail -n +2 | awk '{print $1}')
    if printf '%s\n' "$libs" | grep -vqE '^(/System/Library/|/usr/lib/)'; then
        fail "$bin links a library outside macOS: $(printf '%s\n' "$libs" | grep -vE '^(/System/Library/|/usr/lib/)')"
    fi
    otool -l "$bin" | grep -qE "^ *(minos|version) $minos$" || fail "$bin does not target macOS $minos"
}

build_target() {
    local target=$1 minos=$2 bin archive
    rustup target add "$target" >/dev/null
    MACOSX_DEPLOYMENT_TARGET=$minos "${COMPILE[@]}" build --release --locked -p r3v3rs3-cli --target "$target"
    bin=target/$target/release/r3
    check_binary "$bin" "$minos"
    archive=$OUT/r3-$target.tar.gz
    # COPYFILE_DISABLE keeps the AppleDouble ._r3 file out of the archive.
    COPYFILE_DISABLE=1 tar -zcf "$archive" -C "$PWD/target/$target/release" r3 -C "$PWD/target" "$LICENSES"
    [ "$(tar -tzf "$archive")" = "$(printf 'r3\n%s' "$LICENSES")" ] || fail "$archive holds more than r3 and $LICENSES"
    echo "built $archive"
}

build() {
    local tag=$1 entry
    check_tree "$tag"
    mkdir -p "$OUT"
    make licenses
    for entry in $TARGETS; do
        build_target "${entry%%:*}" "${entry##*:}"
    done
}

wait_for_draft() {
    local tag=$1 deadline draft
    deadline=$(($(date +%s) + DRAFT_TIMEOUT))
    while :; do
        draft=$(gh release view "$tag" --json isDraft --jq .isDraft 2>/dev/null || echo missing)
        case $draft in
        true) return ;;
        false) fail "release $tag is already published; the archives go only into a draft" ;;
        esac
        [ "$(date +%s)" -lt "$deadline" ] || fail "no draft release $tag after ${DRAFT_TIMEOUT}s"
        echo "waiting for the draft release $tag"
        sleep 15
    done
}

upload() {
    local tag=$1 entry archives=()
    for entry in $TARGETS; do
        archives+=("$OUT/r3-${entry%%:*}.tar.gz")
    done
    for archive in "${archives[@]}"; do
        [ -f "$archive" ] || fail "$archive is missing; run the build first"
    done
    wait_for_draft "$tag"
    gh release upload "$tag" --clobber "${archives[@]}"
    echo "uploaded ${archives[*]} to $tag"
}

main() {
    local mode=${1:-all} tag
    tag=$(resolve_tag)
    case $mode in
    build) build "$tag" ;;
    upload) upload "$tag" ;;
    all) build "$tag" && upload "$tag" ;;
    *) fail "unknown mode $mode; use build, upload or all" ;;
    esac
}

main "$@"
