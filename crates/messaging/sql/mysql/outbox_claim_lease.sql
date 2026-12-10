UPDATE rume_outbox SET status = 'inflight', lease_token = ?, lease_expires_at = CAST(UNIX_TIMESTAMP(NOW(3)) * 1000 AS SIGNED) + ? WHERE id = ? AND status = 'pending'
