#!/usr/bin/env bash

# Prints "false" only when a push to main changed nothing but README.md and
# docs/**, which the image does not contain. Every other case prints "true",
# including any case where the changed files cannot be determined, so a doubt
# always builds.
#
# This reads the full diff from git. A workflow-level paths-ignore filter is
# not used because GitHub evaluates it against a bounded list of changed files.

set -euo pipefail

if [[ $# -ne 4 ]]; then
  echo "usage: $0 <event-name> <ref> <before-sha> <after-sha>" >&2
  exit 2
fi

event_name="$1"
ref="$2"
before="$3"
after="$4"

if [[ "$event_name" != "push" || "$ref" != "refs/heads/main" ]]; then
  echo true
  exit 0
fi

if [[ ! "$before" =~ ^[0-9a-f]{40}$ || "$before" =~ ^0+$ ]] ||
  ! git cat-file -e "${before}^{commit}" 2>/dev/null ||
  ! git cat-file -e "${after}^{commit}" 2>/dev/null; then
  echo true
  exit 0
fi

# --no-renames lists both sides of a move, so moving a source file into docs/
# still counts as a source change.
if ! changed="$(git diff --no-renames --name-only "$before" "$after" 2>/dev/null)" ||
  [[ -z "$changed" ]]; then
  echo true
  exit 0
fi

while IFS= read -r path; do
  if [[ "$path" != "README.md" && "$path" != docs/* ]]; then
    echo true
    exit 0
  fi
done <<<"$changed"

echo false
