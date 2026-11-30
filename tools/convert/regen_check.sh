#!/usr/bin/env bash
# Regenerate every converter-generated entry of a Bazel Central Registry checkout in place and
# report what changed: the parity check of the converter against the published entries.
#
#   tools/convert/regen_check.sh <registry checkout> [converter target]
#
# Runs from a clone of rules_cc_autoconf.  The checkout must be clean; each entry is regenerated
# with the flags its banner records (`--inline-checks` for gawk), then `git diff --stat` says
# which entries the converter no longer reproduces.  The converter target defaults to the
# Python `//tools/convert:convert`; pass `//tools/convert:convert_rs` for the Rust port.
set -euo pipefail

registry=${1:?usage: regen_check.sh <registry checkout> [converter target]}
target=${2:-//tools/convert:convert}
registry=$(cd "$registry" && pwd)
root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"

if [ -n "$(git -C "$registry" status --porcelain -- modules)" ]; then
    echo "regen_check: $registry has uncommitted changes under modules/; commit or stash them first" >&2
    exit 2
fi

# The banner records the entry path as `../bazel-central-registry/modules/<name>/<version>`,
# relative to the clone's parent, and regenerating with any other spelling rewrites it; so the
# checkout must be the clone's sibling of that name.
expected=$(cd "$(dirname "$root")/bazel-central-registry" 2>/dev/null && pwd || true)
if [ "$expected" != "$registry" ]; then
    echo "regen_check: the registry must be the clone's sibling ../bazel-central-registry (the path the banners record); got $registry" >&2
    exit 2
fi

bazel build "$target"
status=0
log=$(mktemp)
trap 'rm -f "$log"' EXIT
for entry in "$registry"/modules/*/*/overlay/autoconf.bzl; do
    dir=$(dirname "$(dirname "$entry")")
    relative=${dir#"$registry/"}
    flags=$(grep -m1 -oE "convert --bcr-entry \S+.*" "$entry" | sed -E 's|convert --bcr-entry \S+||')
    echo "=== $relative$flags"
    # shellcheck disable=SC2086
    if bazel run --ui_event_filters=-info --noshow_progress "$target" -- \
            convert --bcr-entry "../bazel-central-registry/$relative" $flags > "$log" 2>&1; then
        echo "    exit=0"
    else
        # An entry whose decisions the current converter finds wanting exits 3 (and still writes
        # what it could); the exit code and the message are part of what two converters must agree on.
        echo "    exit=$? $(grep -m1 -E 'decision\(s\) required|^error|Error' "$log" || true)"
        status=1
    fi
done
echo
echo "=== changed by the regeneration:"
git -C "$registry" --no-pager diff --stat -- modules
if [ -n "$(git -C "$registry" status --porcelain -- modules)" ]; then
    status=1
fi
exit $status
