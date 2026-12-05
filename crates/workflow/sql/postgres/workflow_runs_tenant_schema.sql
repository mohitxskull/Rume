ALTER TABLE rume_workflow_runs ADD COLUMN tenant_id VARCHAR(128) NULL;
CREATE INDEX IF NOT EXISTS idx_rume_workflow_runs_tenant ON rume_workflow_runs (tenant_id, id);
