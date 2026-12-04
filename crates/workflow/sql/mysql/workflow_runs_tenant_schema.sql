-- Why: MySQL 8 has no `ADD COLUMN IF NOT EXISTS` or `CREATE INDEX IF NOT EXISTS`.
-- Idempotency is provided by the append-only `rume_migrations` ledger, which
-- runs each migration exactly once per database (same contract as the lease
-- migration above).
ALTER TABLE rume_workflow_runs ADD COLUMN tenant_id VARCHAR(128) NULL;
CREATE INDEX idx_rume_workflow_runs_tenant ON rume_workflow_runs (tenant_id, id);
