SELECT retry_count FROM rume_outbox WHERE id = ?1 AND lease_token = ?2 AND status = 'inflight' AND lease_expires_at > CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)
