#!/usr/bin/env bash

set -euo pipefail

# Cases set AUTO_DEPLOY_PRODUCTION themselves; ignore any value from the caller.
unset AUTO_DEPLOY_PRODUCTION

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
builder="$script_dir/build-deploy-payload.sh"
sha="0123456789abcdef0123456789abcdef01234567"
repository="divinevideo/divine-push-service"

assert_payload() {
  local description="$1"
  local event_name="$2"
  local ref="$3"
  local include_production_input="$4"
  local ref_name="$5"
  local expected_environments="$6"
  local expected_auto_promote="$7"
  local payload

  payload="$(AUTO_DEPLOY_PRODUCTION="${AUTO_DEPLOY_PRODUCTION:-}" \
    $builder "$event_name" "$ref" "$include_production_input" "$sha" "$repository" "$ref_name")"

  jq -e \
    --argjson expected_environments "$expected_environments" \
    --argjson expected_auto_promote "$expected_auto_promote" \
    --arg sha "$sha" \
    --arg repository "$repository" '
      .event_type == "image-deploy"
      and .client_payload.application == "divine-push-service"
      and .client_payload.environments == $expected_environments
      and .client_payload.images == [{"name":"divine-push-service","tag":"0123456"}]
      and .client_payload.source_repo == $repository
      and .client_payload.source_sha == $sha
      and ((.client_payload.auto_promote // false) == $expected_auto_promote)
      and (
        if (.client_payload.environments | index("production")) != null then
          .client_payload.auto_promote == true
        else
          (.client_payload | has("auto_promote") | not)
        end
      )
    ' >/dev/null <<<"$payload"

  echo "ok - $description"
}

assert_payload \
  "push to main excludes production" \
  "push" "refs/heads/main" "false" "main" \
  '["poc","staging"]' "false"

AUTO_DEPLOY_PRODUCTION=true assert_payload \
  "push to main deploys production when auto-deploy is on" \
  "push" "refs/heads/main" "false" "main" \
  '["poc","staging","production"]' "true"

AUTO_DEPLOY_PRODUCTION=false assert_payload \
  "push to main excludes production when auto-deploy is off" \
  "push" "refs/heads/main" "false" "main" \
  '["poc","staging"]' "false"

AUTO_DEPLOY_PRODUCTION=true assert_payload \
  "auto-deploy does not cover pushes to other branches" \
  "push" "refs/heads/feature" "false" "feature" \
  '["poc","staging"]' "false"

AUTO_DEPLOY_PRODUCTION=true assert_payload \
  "auto-deploy does not cover manual runs without opt-in" \
  "workflow_dispatch" "refs/heads/main" "false" "main" \
  '["poc","staging"]' "false"

assert_payload \
  "version tag authorizes production auto-promotion" \
  "push" "refs/tags/v1.2.3" "false" "v1.2.3" \
  '["poc","staging","production"]' "true"

assert_payload \
  "manual production opt-in authorizes auto-promotion" \
  "workflow_dispatch" "refs/heads/main" "true" "main" \
  '["poc","staging","production"]' "true"

assert_payload \
  "manual dispatch without opt-in excludes production" \
  "workflow_dispatch" "refs/heads/main" "false" "main" \
  '["poc","staging"]' "false"

assert_payload \
  "manual dispatch of a version tag includes production" \
  "workflow_dispatch" "refs/tags/v1.2.3" "false" "v1.2.3" \
  '["poc","staging","production"]' "true"

registry_push="$script_dir/production-registry-push.sh"

assert_registry_push() {
  local description="$1"
  local event_name="$2"
  local ref="$3"
  local deploys_production="$4"
  local expected="$5"
  local actual

  actual="$($registry_push "$event_name" "$ref" "$deploys_production")"
  if [[ "$actual" != "$expected" ]]; then
    echo "not ok - $description: expected $expected, got $actual" >&2
    exit 1
  fi

  echo "ok - $description"
}

assert_registry_push \
  "push to main publishes to the production registry" \
  "push" "refs/heads/main" "false" "true"

assert_registry_push \
  "production deployment publishes to the production registry" \
  "push" "refs/tags/v1.2.3" "true" "true"

assert_registry_push \
  "manual production opt-in publishes to the production registry" \
  "workflow_dispatch" "refs/heads/feature" "true" "true"

assert_registry_push \
  "manual dispatch of main without opt-in skips the production registry" \
  "workflow_dispatch" "refs/heads/main" "false" "false"

assert_registry_push \
  "push to another branch skips the production registry" \
  "push" "refs/heads/feature" "false" "false"
