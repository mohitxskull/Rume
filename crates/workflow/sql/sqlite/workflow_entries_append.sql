INSERT INTO rume_workflow_entries
    (run_id, seq, kind, entry_key, status, payload, error, created_at)
SELECT ?, COALESCE(MAX(seq), 0) + 1, ?, ?, ?, ?, ?,
       CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)
FROM rume_workflow_entries
WHERE run_id = ?;
