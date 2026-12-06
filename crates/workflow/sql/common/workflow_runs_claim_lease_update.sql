UPDATE rume_workflow_runs SET lease_token = ?, leased_until = {db_now} + ? WHERE id = ? AND status NOT IN ('completed', 'failed', 'cancelled') AND (leased_until IS NULL OR leased_until <= {db_now})
