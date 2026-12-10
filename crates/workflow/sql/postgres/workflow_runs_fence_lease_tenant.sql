SELECT id FROM rume_workflow_runs
WHERE id = $1
  AND tenant_id = $3
  AND lease_token = $2
  AND leased_until > (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT
  AND status NOT IN ('completed', 'failed', 'cancelled')
FOR UPDATE;
