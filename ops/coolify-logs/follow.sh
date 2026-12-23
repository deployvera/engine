#!/bin/bash
# SPDX-License-Identifier: FSL-1.1-ALv2
# Keeps the engine's copy of Coolify's deployments and build logs a few seconds behind Coolify
# (docs/admin-ui.md, "The copy"). As root, by engine-coolify-follow.service; a start looks two days back.
set -euo pipefail
env_file=${ENGINE_ENV_FILE:-/etc/engine/engine.env}
url=$(sed -n 's/^ENGINE_DATABASE_URL=//p' "$env_file") plain=$(sed -n 's/^ENGINE_DATABASE_ALLOW_PLAINTEXT=//p' "$env_file")

# One psql for good. Variables by name only, never a value. csv with a quote and a delimiter that
# JSON never holds: one untouched JSON object per line. The next round starts where this one began.
questions() {
  echo "select now() - interval '2 days' as since \gset"
  while cat <<'SQL'
select clock_timestamp() - interval '10 seconds' as next \gset
copy (
  select json_build_object(
    'application', a.uuid,
    'names', coalesce((select json_agg(distinct e.key) from environment_variables e
        where e.resourceable_type = 'App\Models\Application' and e.resourceable_id = a.id), '[]'),
    'deployment', json_build_object(
      'deployment_uuid', q.deployment_uuid, 'status', q.status, 'commit', q.commit,
      'commit_message', q.commit_message,
      'created_at', to_char(q.created_at, 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"'),
      'finished_at', to_char(q.finished_at, 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"'),
      'is_webhook', q.is_webhook, 'is_api', q.is_api, 'is_mcp', q.is_mcp, 'rollback', q.rollback,
      'force_rebuild', q.force_rebuild, 'restart_only', q.restart_only,
      'pull_request_id', q.pull_request_id),
    'logs', q.logs)
  from application_deployment_queues q join applications a on a.id::text = q.application_id
  where q.updated_at >= :'since'::timestamptz at time zone 'UTC'
     or (q.status in ('queued', 'in_progress') and q.created_at > now() - interval '2 days')
  order by q.id
) to stdout with (format csv, quote e'\x01', delimiter e'\x02');
\set since :next
\echo {"beat":true}
SQL
  do sleep 2; done
}
questions \
  | docker exec -i coolify-db psql -X -q -v ON_ERROR_STOP=1 -U coolify -d coolify \
  | ENGINE_DATABASE_URL=$url ENGINE_DATABASE_ALLOW_PLAINTEXT=$plain /opt/engine/current/engine-api import-coolify-logs
