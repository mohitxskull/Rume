-- Rebuild the journal without the run foreign key (the inverse of the cascade
-- migration). Existing entries are kept, including any that no longer have a
-- run: without the foreign key they are allowed again.
CREATE TABLE rume_workflow_entries_no_cascade (
    run_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    kind TEXT NOT NULL,
    entry_key TEXT NOT NULL,
    status TEXT NOT NULL,
    payload TEXT NOT NULL,
    error TEXT,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (run_id, seq)
);

INSERT INTO rume_workflow_entries_no_cascade
    (run_id, seq, kind, entry_key, status, payload, error, created_at)
SELECT run_id, seq, kind, entry_key, status, payload, error, created_at
FROM rume_workflow_entries;

DROP TABLE rume_workflow_entries;

ALTER TABLE rume_workflow_entries_no_cascade RENAME TO rume_workflow_entries;

CREATE INDEX IF NOT EXISTS idx_rume_workflow_entries_created_at
ON rume_workflow_entries (created_at);
