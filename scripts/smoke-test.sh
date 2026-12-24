#!/bin/sh
# Checks that a built skx runs, away from the machine's own config.
#
#   scripts/smoke-test.sh path/to/skx 0.1.0
set -eu

usage="usage: scripts/smoke-test.sh <skx binary> <version>"
binary=$(cd "$(dirname "${1:?$usage}")" && pwd)/$(basename "$1")
version=${2:?$usage}

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/home" "$work/workspace" "$work/demo"
cat > "$work/demo/SKILL.md" <<'SKILL'
---
name: demo
description: Checks a release build
---
Say hello.
SKILL

export SKX_HOME="$work/home"
cd "$work/workspace"
reported=$("$binary" --version)
if [ "$reported" != "skx $version" ]; then
    echo "expected version $version, but the binary says: $reported" >&2
    exit 1
fi
"$binary" init
"$binary" add ../demo --agent claude_code,cursor
"$binary" sync
"$binary" audit
test -f .claude/skills/demo/SKILL.md
test -f .cursor/rules/demo.mdc
