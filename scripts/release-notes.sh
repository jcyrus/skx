#!/bin/sh
# Prints the CHANGELOG.md section for a version, and fails if there is none.
#
#   scripts/release-notes.sh 0.1.0
set -eu

version=${1:?usage: scripts/release-notes.sh <version>}
changelog=$(dirname "$0")/../CHANGELOG.md

notes=$(awk -v heading="## [$version]" '
    /^## /  { if (found) exit; found = (index($0, heading) == 1); next }
    found
' "$changelog")

if [ -z "$(printf '%s' "$notes" | tr -d '[:space:]')" ]; then
    echo "CHANGELOG.md has no notes under \"## [$version]\"" >&2
    exit 1
fi
printf '%s\n' "$notes"
