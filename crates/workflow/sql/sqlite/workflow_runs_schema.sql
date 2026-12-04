CREATE TABLE IF NOT EXISTS rume_workflow_runs (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  input BLOB NOT NULL,
  status TEXT NOT NULL,
  entries TEXT NOT NULL,
  output BLOB NULL,
  error TEXT NULL,
  wake_at INTEGER NULL,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_rume_workflow_runs_status_wake ON rume_workflow_runs (status, wake_at);
CREATE INDEX IF NOT EXISTS idx_rume_workflow_runs_name ON rume_workflow_runs (name);