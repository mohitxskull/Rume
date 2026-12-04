ALTER TABLE rume_workflow_runs ADD COLUMN lease_token VARCHAR(64) NULL;
ALTER TABLE rume_workflow_runs ADD COLUMN leased_until BIGINT NULL;