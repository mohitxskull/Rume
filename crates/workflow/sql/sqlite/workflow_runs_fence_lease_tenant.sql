SELECT id FROM rume_workflow_runs
WHERE id = ?
  AND tenant_id = ?
  AND lease_token = ?
  AND leased_until > CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)
  AND status NOT IN ('completed', 'failed', 'cancelled');
