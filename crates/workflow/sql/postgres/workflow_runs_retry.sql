UPDATE rume_workflow_runs SET entries = $1, status = 'pending', wake_at = NULL, error = NULL, updated_at = $2 WHERE id = $3 AND status = 'failed'
