CREATE TABLE IF NOT EXISTS rume_workflow_runs (
  id VARCHAR(64) PRIMARY KEY,
  name VARCHAR(255) NOT NULL,
  input LONGBLOB NOT NULL,
  status VARCHAR(32) NOT NULL,
  entries LONGTEXT NOT NULL,
  output LONGBLOB NULL,
  error TEXT NULL,
  wake_at BIGINT NULL,
  created_at BIGINT NOT NULL,
  updated_at BIGINT NOT NULL,
  INDEX idx_rume_workflow_runs_status_wake (status, wake_at),
  INDEX idx_rume_workflow_runs_name (name)
);