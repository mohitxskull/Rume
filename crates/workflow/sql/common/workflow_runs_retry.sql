UPDATE rume_workflow_runs SET entries = ?, status = 'pending', wake_at = NULL, error = NULL, updated_at = ? WHERE id = ? AND status = 'failed'
