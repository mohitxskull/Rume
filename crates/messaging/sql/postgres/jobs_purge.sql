DELETE FROM rume_jobs
WHERE id IN (
    SELECT id FROM rume_jobs
    WHERE status = 'completed'
      AND completed_at <= (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT - $1
    LIMIT 1000
);
