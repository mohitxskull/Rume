DELETE FROM rume_jobs
WHERE id IN (
    SELECT id FROM rume_jobs
    WHERE status = 'completed'
      AND completed_at <= CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER) - ?1
    LIMIT 1000
);
