UPDATE rume_workflow_runs SET lease_token = NULL, leased_until = NULL WHERE id = ? AND lease_token = ?
