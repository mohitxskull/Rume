DELETE FROM rume_jobs WHERE status = 'purged';
CREATE INDEX idx_rume_jobs_purge ON rume_jobs (status, completed_at);
CREATE INDEX idx_rume_jobs_in_flight ON rume_jobs (status, lease_expires_at);
