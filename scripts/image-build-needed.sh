#!/usr/bin/env bash

# Prints "false" only when a push to main changed nothing but README.md and
# docs/**, which the image does not contain, and the workflow run for the
# previous head of main succeeded. Every other case prints "true", including
# any case where the changed files cannot be determined, so a doubt always
# builds.
#
# The previous run matters because a run that was cancelled or failed did not
# finish publishing and dispatching (it may have published to some registries):
# the docs-only push after it has to build and carry its changes.
#
# This reads the full diff from git. A workflow-level paths-ignore filter is
# not used because GitHub evaluates it against a bounded list of changed files.

set -euo pipefail

if [[ $# -ne 5 ]]; then
  echo "usage: $0 <event-name> <ref> <before-sha> <after-sha> <previous-run-succeeded>" >&2
  exit 2
fi

event_name="$1"
ref="$2"
before="$3"
after="$4"
previous_run_succeeded="$5"

if [[ "$event_name" != "push" || "$ref" != "refs/heads/main" ||
  "$previous_run_succeeded" != "true" ]]; then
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
# still counts as a source change. -z keeps paths raw and NUL-delimited, so a
# path git would otherwise quote (non-ASCII, tabs, newlines) still matches.
changed_file="$(mktemp)"
trap 'rm -f "$changed_file"' EXIT

if ! git diff --no-renames --name-only -z "$before" "$after" >"$changed_file" 2>/dev/null ||
  [[ ! -s "$changed_file" ]]; then
  echo true
  exit 0
fi

while IFS= read -r -d '' path; do
  if [[ "$path" != "README.md" && "$path" != docs/* ]]; then
    echo true
    exit 0
  fi
done <"$changed_file"

echo false
