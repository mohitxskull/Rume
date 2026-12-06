CREATE TABLE IF NOT EXISTS rume_workflow_entries (
    run_id VARCHAR(128) NOT NULL,
    seq BIGINT NOT NULL,
    kind VARCHAR(32) NOT NULL,
    entry_key VARCHAR(255) NOT NULL,
    status VARCHAR(32) NOT NULL,
    payload LONGTEXT NOT NULL,
    error TEXT,
    created_at BIGINT NOT NULL,
    PRIMARY KEY (run_id, seq),
    INDEX idx_rume_workflow_entries_created_at (created_at)
);
