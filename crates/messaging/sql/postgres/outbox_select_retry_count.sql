SELECT retry_count FROM rume_outbox WHERE id = $1 AND lease_token = $2 AND status = 'inflight' AND lease_expires_at > FLOOR(EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT
