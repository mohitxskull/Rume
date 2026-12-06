DELETE FROM rume_jobs
WHERE status = 'completed'
  AND completed_at <= FLOOR(UNIX_TIMESTAMP(NOW(3)) * 1000) - ?
LIMIT 1000;
