UPDATE rume_locks
SET expires_at = 0
WHERE resource = $1 AND lease_id = $2 AND expires_at > 0
