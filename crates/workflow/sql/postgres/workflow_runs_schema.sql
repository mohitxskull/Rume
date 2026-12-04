CREATE TABLE IF NOT EXISTS rume_workflow_runs (
  id VARCHAR(64) PRIMARY KEY,
  name VARCHAR(255) NOT NULL,
  input BYTEA NOT NULL,
  status VARCHAR(32) NOT NULL,
  entries TEXT NOT NULL,
  output BYTEA NULL,
  error TEXT NULL,
  wake_at BIGINT NULL,
  created_at BIGINT NOT NULL,
  updated_at BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_rume_workflow_runs_status_wake ON rume_workflow_runs (status, wake_at);
CREATE INDEX IF NOT EXISTS idx_rume_workflow_runs_name ON rume_workflow_runs (name);