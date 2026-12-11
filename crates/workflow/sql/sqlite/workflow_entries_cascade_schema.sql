-- Make the journal a real child of its run so deleting a run deletes its
-- entries. SQLite cannot add a foreign key in place, so rebuild the table.
-- Orphaned entries (whose run is already gone) are dropped: they can never be
-- read again and would fail the new foreign key during the copy.
CREATE TABLE rume_workflow_entries_cascade (
    run_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    kind TEXT NOT NULL,
    entry_key TEXT NOT NULL,
    status TEXT NOT NULL,
    payload TEXT NOT NULL,
    error TEXT,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (run_id, seq),
    FOREIGN KEY (run_id) REFERENCES rume_workflow_runs(id) ON DELETE CASCADE
);

INSERT INTO rume_workflow_entries_cascade
    (run_id, seq, kind, entry_key, status, payload, error, created_at)
SELECT e.run_id, e.seq, e.kind, e.entry_key, e.status, e.payload, e.error, e.created_at
FROM rume_workflow_entries e
WHERE EXISTS (SELECT 1 FROM rume_workflow_runs r WHERE r.id = e.run_id);

DROP TABLE rume_workflow_entries;

ALTER TABLE rume_workflow_entries_cascade RENAME TO rume_workflow_entries;

CREATE INDEX IF NOT EXISTS idx_rume_workflow_entries_created_at
ON rume_workflow_entries (created_at);
