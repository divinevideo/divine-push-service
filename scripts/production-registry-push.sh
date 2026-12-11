#!/usr/bin/env bash

# Prints "true" when the run must also publish the image to the production
# registry. Publishing there is not a production deployment: a push to main
# publishes so the tag deployed to staging can later be promoted, while the
# deploy payload still leaves production out.

set -euo pipefail

if [[ $# -ne 3 ]]; then
  echo "usage: $0 <event-name> <ref> <deploys-production>" >&2
  exit 2
fi

event_name="$1"
ref="$2"
deploys_production="$3"

if [[ "$deploys_production" == "true" ]] ||
  [[ "$event_name" == "push" && "$ref" == "refs/heads/main" ]]; then
  echo true
else
  echo false
fi
