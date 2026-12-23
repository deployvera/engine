#!/bin/bash
# SPDX-License-Identifier: FSL-1.1-ALv2
# Build logs of Coolify into the engine's copy, scrubbed (docs/admin-ui.md, "The copy"). As root.
#   import.sh [days]   deployments of the last DAYS days (default 2); 0 is all of them
set -euo pipefail
days=${1:-2}
[[ $days =~ ^[0-9]{1,4}$ ]] || { echo "days must be a number" >&2; exit 1; }
env_file=${ENGINE_ENV_FILE:-/etc/engine/engine.env}
url=$(sed -n 's/^ENGINE_DATABASE_URL=//p' "$env_file") plain=$(sed -n 's/^ENGINE_DATABASE_ALLOW_PLAINTEXT=//p' "$env_file")
# csv with a quote and a delimiter that JSON never holds: one untouched JSON object per line.
docker exec coolify-db psql -X -q -v ON_ERROR_STOP=1 -U coolify -d coolify -c "copy (
    select json_build_object('id', deployment_uuid, 'logs', logs) from application_deployment_queues
    where logs is not null and finished_at is not null
      and ($days = 0 or created_at > now() - interval '$days days') order by id
  ) to stdout with (format csv, quote e'\\x01', delimiter e'\\x02')" </dev/null \
  | ENGINE_DATABASE_URL=$url ENGINE_DATABASE_ALLOW_PLAINTEXT=$plain nice /opt/engine/current/engine-api import-coolify-logs
