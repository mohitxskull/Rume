SELECT id FROM rume_workflow_runs WHERE status IN ('completed', 'failed', 'cancelled') AND updated_at < $1
