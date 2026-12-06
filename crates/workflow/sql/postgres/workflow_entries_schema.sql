CREATE TABLE IF NOT EXISTS rume_workflow_entries (
    run_id VARCHAR(128) NOT NULL,
    seq BIGINT NOT NULL,
    kind VARCHAR(32) NOT NULL,
    entry_key TEXT NOT NULL,
    status VARCHAR(32) NOT NULL,
    payload TEXT NOT NULL,
    error TEXT,
    created_at BIGINT NOT NULL,
    PRIMARY KEY (run_id, seq)
);

CREATE INDEX IF NOT EXISTS idx_rume_workflow_entries_created_at
ON rume_workflow_entries (created_at);
