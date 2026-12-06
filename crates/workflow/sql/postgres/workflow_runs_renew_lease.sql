UPDATE rume_workflow_runs SET leased_until = {db_now} + $1 WHERE id = $2 AND lease_token = $3 AND leased_until > {db_now}
