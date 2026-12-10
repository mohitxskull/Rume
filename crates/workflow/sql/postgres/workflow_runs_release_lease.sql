UPDATE rume_workflow_runs SET lease_token = NULL, leased_until = NULL WHERE id = $1 AND lease_token = $2
