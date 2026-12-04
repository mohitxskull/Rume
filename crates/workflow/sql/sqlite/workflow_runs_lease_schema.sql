ALTER TABLE rume_workflow_runs ADD COLUMN lease_token TEXT NULL;
ALTER TABLE rume_workflow_runs ADD COLUMN leased_until INTEGER NULL;