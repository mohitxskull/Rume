INSERT INTO rume_workflow_entries
    (run_id, seq, kind, entry_key, status, payload, error, created_at)
SELECT ?, COALESCE(MAX(seq), 0) + 1, ?, ?, ?, ?, ?,
       CAST(UNIX_TIMESTAMP(NOW(3)) * 1000 AS SIGNED)
FROM rume_workflow_entries
WHERE run_id = ?;
