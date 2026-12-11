#!/usr/bin/env bash

set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
detector="$script_dir/image-build-needed.sh"
repo="$(mktemp -d)"
trap 'rm -rf "$repo"' EXIT

cd "$repo"
git init -q
commit() {
  git add -A
  git -c user.name=test -c user.email=test@example.invalid commit -q -m "$1"
  git rev-parse HEAD
}

mkdir -p docs src
echo a >README.md
echo a >docs/guide.md
echo a >src/main.rs
base="$(commit base)"

echo b >docs/guide.md
echo b >README.md
docs_only="$(commit docs)"

echo b >src/main.rs
echo c >docs/guide.md
mixed="$(commit mixed)"

git mv src/main.rs docs/main.rs
moved="$(commit move)"

mkdir -p other/docs
echo a >other/docs/guide.md
echo a >README.md.bak
lookalike="$(commit lookalike)"

zero="0000000000000000000000000000000000000000"
missing="1111111111111111111111111111111111111111"

assert_build() {
  local description="$1"
  local expected="$2"
  shift 2
  local actual

  actual="$("$detector" "$@")"
  if [[ "$actual" != "$expected" ]]; then
    echo "not ok - $description: expected $expected, got $actual" >&2
    exit 1
  fi

  echo "ok - $description"
}

assert_build "docs-only push to main skips the build" \
  false push refs/heads/main "$base" "$docs_only" true
assert_build "push that also changes source builds" \
  true push refs/heads/main "$docs_only" "$mixed" true
assert_build "multi-commit push with one source change builds" \
  true push refs/heads/main "$base" "$mixed" true
assert_build "moving a source file into docs builds" \
  true push refs/heads/main "$mixed" "$moved" true
assert_build "paths that only resemble docs build" \
  true push refs/heads/main "$moved" "$lookalike" true
assert_build "unknown previous commit builds" \
  true push refs/heads/main "$missing" "$docs_only" true
assert_build "all-zero previous commit builds" \
  true push refs/heads/main "$zero" "$docs_only" true
assert_build "empty previous commit builds" \
  true push refs/heads/main "" "$docs_only" true
assert_build "empty diff builds" \
  true push refs/heads/main "$docs_only" "$docs_only" true
assert_build "docs-only version tag builds" \
  true push refs/tags/v1.2.3 "$base" "$docs_only" true
assert_build "docs-only manual run builds" \
  true workflow_dispatch refs/heads/main "$base" "$docs_only" true
assert_build "docs-only pull request builds" \
  true pull_request refs/pull/1/merge "$base" "$docs_only" true
assert_build "docs-only push after a cancelled or failed run builds" \
  true push refs/heads/main "$base" "$docs_only" false
assert_build "docs-only push with an unknown previous run builds" \
  true push refs/heads/main "$base" "$docs_only" ""

printf 'b\n' >"docs/résumé.md"
printf 'b\n' >"docs/tab	name.md"
printf 'b\n' >"docs/line
break.md"
unusual="$(commit unusual)"
assert_build "docs paths that git would quote skip the build" \
  false push refs/heads/main "$lookalike" "$unusual" true
