UPDATE rume_workflow_runs SET leased_until = {db_now} + ? WHERE id = ? AND lease_token = ? AND leased_until > {db_now}
