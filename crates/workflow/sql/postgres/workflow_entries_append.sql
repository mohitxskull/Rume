INSERT INTO rume_workflow_entries
    (run_id, seq, kind, entry_key, status, payload, error, created_at)
SELECT $1, COALESCE(MAX(seq), 0) + 1, $2, $3, $4, $5, $6,
       (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT
FROM rume_workflow_entries
WHERE run_id = $1;
