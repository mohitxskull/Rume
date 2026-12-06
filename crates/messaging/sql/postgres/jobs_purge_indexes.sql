DELETE FROM rume_jobs WHERE status = 'purged';
CREATE INDEX IF NOT EXISTS idx_rume_jobs_purge ON rume_jobs (status, completed_at);
CREATE INDEX IF NOT EXISTS idx_rume_jobs_in_flight ON rume_jobs (lease_expires_at) WHERE status = 'in_flight';
