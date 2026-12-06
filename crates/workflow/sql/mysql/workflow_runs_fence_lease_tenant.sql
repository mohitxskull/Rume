SELECT id FROM rume_workflow_runs
WHERE id = ?
  AND tenant_id = ?
  AND lease_token = ?
  AND leased_until > CAST(UNIX_TIMESTAMP(NOW(3)) * 1000 AS SIGNED)
  AND status NOT IN ('completed', 'failed', 'cancelled')
FOR UPDATE;
